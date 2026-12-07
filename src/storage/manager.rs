//! 云盘实例工厂与生命周期管理。

use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::config::PerformanceConfig;
use crate::storage::traits::{FileMeta, ProviderCapabilities, Quota, StorageProvider};
use crate::utils::credential::CredentialCipher;
use crate::utils::db::{now_ms, Db};
use crate::utils::error::{FluxError, Result, StorageError};
use crate::utils::http_client::HttpClient;

/// 分片上传的单片大小（8MiB，兼顾内存占用与并发效率）。
pub const UPLOAD_PART_SIZE: u64 = 8 * 1024 * 1024;

/// 存储实例的公开描述（不含任何凭证）。
#[derive(Debug, Clone, Serialize)]
pub struct StorageRecord {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub mount_path: String,
    /// 云盘内置根目录（虚拟路径，如 `/电影`）；`/` 表示云盘根目录。
    pub root_path: String,
    /// 解析后的云盘根目录 file_id；未启用/尚未解析时为空。
    pub root_file_id: Option<String>,
    /// 该挂载路径是否启用元数据缓存。
    pub cache_enabled: bool,
    /// 该挂载路径是否启用文件名/内容加密。
    pub encrypt_enabled: bool,
    pub enabled: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_error: Option<String>,
    pub last_sync_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderField {
    pub name: &'static str,
    pub label: &'static str,
    /// text / password / number / bool
    pub kind: &'static str,
    pub placeholder: &'static str,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub fields: Vec<ProviderField>,
    pub capabilities: ProviderCapabilities,
}

pub struct StorageManager {
    http: HttpClient,
    perf: PerformanceConfig,
    providers: RwLock<HashMap<String, Arc<dyn StorageProvider>>>,
    records: RwLock<HashMap<String, StorageRecord>>,
    configs: RwLock<HashMap<String, Value>>,
    quotas: RwLock<HashMap<String, (Quota, Instant)>>,
    cipher: CredentialCipher,
}

impl StorageManager {
    pub fn new(http: HttpClient, perf: PerformanceConfig, cipher: CredentialCipher) -> Self {
        Self {
            http,
            perf,
            providers: RwLock::new(HashMap::new()),
            records: RwLock::new(HashMap::new()),
            configs: RwLock::new(HashMap::new()),
            quotas: RwLock::new(HashMap::new()),
            cipher,
        }
    }

    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    pub fn performance(&self) -> &PerformanceConfig {
        &self.perf
    }

    /// 从数据库恢复所有云盘实例；单个实例失败不影响其他实例。
    pub async fn load(&self, db: &Db) -> Result<()> {
        let rows = sqlx::query(
            "SELECT id, name, provider, config, mount_path, root_path, root_file_id, cache_enabled, encrypt_enabled,
                    enabled, created_at, updated_at, last_error, last_sync_at
             FROM storages ORDER BY created_at ASC",
        )
        .fetch_all(db.pool())
        .await?;

        for row in rows {
            use sqlx::Row;
            let record = StorageRecord {
                id: row.get("id"),
                name: row.get("name"),
                provider: row.get("provider"),
                mount_path: row.get("mount_path"),
                root_path: row.get("root_path"),
                root_file_id: row.get("root_file_id"),
                cache_enabled: row.get::<i64, _>("cache_enabled") != 0,
                encrypt_enabled: row.get::<i64, _>("encrypt_enabled") != 0,
                enabled: row.get::<i64, _>("enabled") != 0,
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
                last_error: row.get("last_error"),
                last_sync_at: row.get("last_sync_at"),
            };
            let raw_config = row.get::<String, _>("config");
            let config: Value = match self.cipher.decrypt_json(&raw_config) {
                Ok(value) => value,
                Err(err) => {
                    tracing::error!(storage = %record.name, "云盘配置解密失败: {err}");
                    Value::Object(Default::default())
                }
            };
            // 先保存配置，确保禁用的云盘在运行时重新启用时仍能构建实例。
            self.configs
                .write()
                .expect("storage configs poisoned")
                .insert(record.id.clone(), config.clone());
            if !record.enabled {
                self.records
                    .write()
                    .expect("storage records poisoned")
                    .insert(record.id.clone(), record);
                continue;
            }
            match Self::build_provider(&record.id, &record.provider, &config, self.http.clone()) {
                Ok(provider) => {
                    self.providers
                        .write()
                        .expect("storage providers poisoned")
                        .insert(record.id.clone(), provider);
                }
                Err(err) => {
                    tracing::warn!(storage = %record.name, "云盘实例初始化失败: {err}");
                    let mut record = record;
                    record.last_error = Some(err.to_string());
                    self.records
                        .write()
                        .expect("storage records poisoned")
                        .insert(record.id.clone(), record);
                    continue;
                }
            }
            self.records
                .write()
                .expect("storage records poisoned")
                .insert(record.id.clone(), record);
        }
        Ok(())
    }

    pub fn get_provider(&self, id: &str) -> Option<Arc<dyn StorageProvider>> {
        self.providers
            .read()
            .expect("storage providers poisoned")
            .get(id)
            .cloned()
    }

    pub fn record(&self, id: &str) -> Option<StorageRecord> {
        self.records
            .read()
            .expect("storage records poisoned")
            .get(id)
            .cloned()
    }

    pub fn config(&self, id: &str) -> Option<Value> {
        self.configs
            .read()
            .expect("storage configs poisoned")
            .get(id)
            .cloned()
    }

    pub fn list(&self) -> Vec<StorageRecord> {
        let mut list: Vec<_> = self
            .records
            .read()
            .expect("storage records poisoned")
            .values()
            .cloned()
            .collect();
        list.sort_by_key(|a| a.created_at);
        list
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.providers
            .read()
            .expect("storage providers poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// 工厂方法：根据类型创建具体适配器。
    pub fn build_provider(
        id: &str,
        provider: &str,
        config: &Value,
        http: HttpClient,
    ) -> std::result::Result<Arc<dyn StorageProvider>, StorageError> {
        let kind = provider.trim().to_ascii_lowercase();
        let instance: Arc<dyn StorageProvider> = match kind.as_str() {
            "local" | "folder" | "local_folder" | "localfolder" => {
                Arc::new(crate::storage::local::LocalProvider::new(id, config)?)
            }
            "webdav" | "webdav_client" => Arc::new(
                crate::storage::webdav_client::WebDavClientProvider::new(id, config, http)?,
            ),
            "aliyundrive_open" | "aliyundrive" | "aliyun" | "ali" => Arc::new(
                crate::storage::aliyundrive::AliyunDriveProvider::new(id, config, http)?,
            ),
            "pan115" | "115" | "115pan" | "115pan_open" => Arc::new(
                crate::storage::pan115::Pan115Provider::new(id, config, http)?,
            ),
            "baidupan" | "baidu" | "baidupan_open" => Arc::new(
                crate::storage::baidupan::BaiduPanProvider::new(id, config, http)?,
            ),
            "tianyi" | "tianyi_cloud" | "189" | "cloud189" => Arc::new(
                crate::storage::tianyi::TianyiProvider::new(id, config, http)?,
            ),
            "s3" | "s3_compatible" | "minio" | "r2" | "oss" => {
                Arc::new(crate::storage::s3::S3Provider::new(id, config, http)?)
            }
            other => {
                return Err(StorageError::Unsupported(format!(
                    "未知的云盘类型: {other}"
                )))
            }
        };
        Ok(instance)
    }

    async fn ensure_mount_path_free(
        &self,
        db: &Db,
        path: &str,
        exclude_id: Option<&str>,
    ) -> Result<()> {
        use sqlx::Row;
        let paths = sqlx::query("SELECT id, mount_path FROM storages WHERE id <> ?")
            .bind(exclude_id.unwrap_or(""))
            .fetch_all(db.pool())
            .await?;
        for row in paths {
            let other: String = row.get("mount_path");
            // 挂载点不能相同，也不能互相嵌套：嵌套会破坏挂载树的删除与权限边界。
            if other == path {
                return Err(FluxError::AlreadyExists(format!(
                    "挂载路径已被占用：{path}。请修改挂载路径，或留空让系统按网盘名称拼音生成并在重名时追加 -2、-3"
                )));
            }
            if other.starts_with(&format!("{path}/")) || path.starts_with(&format!("{other}/")) {
                return Err(FluxError::AlreadyExists(format!(
                    "挂载路径不能与已有云盘嵌套：{path}（已有 {other}）。请改用独立的平级路径"
                )));
            }
        }
        Ok(())
    }

    /// 将云盘内置路径解析成适配器使用的 file_id。空路径/`/` 直接返回根 ID。
    pub async fn resolve_root_file_id(
        provider: &dyn StorageProvider,
        root_path: &str,
    ) -> std::result::Result<String, StorageError> {
        let path = crate::config::normalize_mount_path(root_path);
        if path == "/" {
            return Ok(provider.root_id());
        }
        let mut current = provider.root_id();
        for segment in path.trim_matches('/').split('/') {
            if segment.is_empty() {
                continue;
            }
            let entries = provider.list_dir(&current).await?;
            let found = entries
                .into_iter()
                .find(|entry| entry.is_dir && entry.name == segment)
                .ok_or_else(|| {
                    StorageError::NotFound(format!("云盘内置目录不存在: {path}（{segment}）"))
                })?;
            current = found.file_id;
        }
        Ok(current)
    }

    /// 生成不冲突的默认挂载点；重名时追加 `-2`、`-3`。
    pub async fn next_available_mount_path(
        &self,
        db: &Db,
        base: &str,
        exclude_id: Option<&str>,
    ) -> Result<String> {
        let base = crate::config::normalize_mount_path(base);
        for index in 1..=9999 {
            let candidate = if index == 1 {
                base.clone()
            } else {
                format!("{base}-{index}")
            };
            if self
                .ensure_mount_path_free(db, &candidate, exclude_id)
                .await
                .is_ok()
            {
                return Ok(candidate);
            }
        }
        Err(FluxError::AlreadyExists(format!(
            "无法为 {base} 生成不冲突的挂载路径"
        )))
    }

    pub fn cache_enabled(&self, id: &str) -> bool {
        self.records
            .read()
            .expect("storage records poisoned")
            .get(id)
            .map(|record| record.cache_enabled)
            .unwrap_or(true)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add(
        &self,
        db: &Db,
        name: &str,
        provider: &str,
        mount_path: &str,
        root_path: &str,
        cache_enabled: bool,
        encrypt_enabled: bool,
        config: Value,
        enabled: bool,
    ) -> Result<StorageRecord> {
        let mut config = config;
        let id = uuid::Uuid::new_v4().to_string();
        let mount_path = crate::config::normalize_mount_path(mount_path);
        let root_path = crate::config::normalize_mount_path(root_path);
        if mount_path == "/" {
            return Err(FluxError::Invalid("云盘挂载路径不能是根目录".into()));
        }
        self.ensure_mount_path_free(db, &mount_path, None).await?;
        let instance = Self::build_provider(&id, provider, &config, self.http.clone())?;
        let mut root_file_id = None;
        if enabled {
            // 首次启用时做一次轻量连通性检查，凭证错误立即反馈。
            instance.refresh_auth().await?;
            merge_credentials(&mut config, instance.export_credentials().await);
            root_file_id = Some(Self::resolve_root_file_id(instance.as_ref(), &root_path).await?);
        }
        let now = now_ms();
        let encrypted_config = self.cipher.encrypt_json(&config)?;
        sqlx::query(
            "INSERT INTO storages
                (id, name, provider, config, mount_path, root_path, root_file_id, cache_enabled, encrypt_enabled, enabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(name)
        .bind(provider)
        .bind(encrypted_config)
        .bind(&mount_path)
        .bind(&root_path)
        .bind(root_file_id.as_deref())
        .bind(if cache_enabled { 1i64 } else { 0 })
        .bind(if encrypt_enabled { 1i64 } else { 0 })
        .bind(if enabled { 1i64 } else { 0 })
        .bind(now)
        .bind(now)
        .execute(db.pool())
        .await?;
        let record = StorageRecord {
            id: id.clone(),
            name: name.to_string(),
            provider: provider.to_string(),
            mount_path,
            root_path,
            root_file_id,
            cache_enabled,
            encrypt_enabled,
            enabled,
            created_at: now,
            updated_at: now,
            last_error: None,
            last_sync_at: None,
        };
        let mut records = self.records.write().expect("storage records poisoned");
        records.insert(id.clone(), record.clone());
        drop(records);
        // 无论是否启用都保留配置，便于之后在运行时直接启用。
        self.configs
            .write()
            .expect("storage configs poisoned")
            .insert(id.clone(), config.clone());
        if enabled {
            self.providers
                .write()
                .expect("storage providers poisoned")
                .insert(id, instance);
        }
        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update(
        &self,
        db: &Db,
        id: &str,
        name: &str,
        provider: &str,
        mount_path: &str,
        root_path: &str,
        cache_enabled: bool,
        encrypt_enabled: bool,
        config: Value,
        enabled: bool,
    ) -> Result<StorageRecord> {
        let mut config = config;
        let mut record = self
            .record(id)
            .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
        let mount_path = crate::config::normalize_mount_path(mount_path);
        let root_path = crate::config::normalize_mount_path(root_path);
        if mount_path == "/" {
            return Err(FluxError::Invalid("云盘挂载路径不能是根目录".into()));
        }
        self.ensure_mount_path_free(db, &mount_path, Some(id))
            .await?;
        let mut root_file_id = record.root_file_id.clone();
        let instance = if enabled {
            let provider = Self::build_provider(id, provider, &config, self.http.clone())?;
            provider.refresh_auth().await?;
            merge_credentials(&mut config, provider.export_credentials().await);
            root_file_id = Some(Self::resolve_root_file_id(provider.as_ref(), &root_path).await?);
            Some(provider)
        } else {
            // 根目录变了但云盘处于停用状态时，等下次启用再解析，避免使用旧根 ID。
            if record.root_path != root_path {
                root_file_id = None;
            }
            None
        };
        let now = now_ms();
        let encrypted_config = self.cipher.encrypt_json(&config)?;
        sqlx::query(
            "UPDATE storages
             SET name = ?, provider = ?, config = ?, mount_path = ?, root_path = ?, root_file_id = ?,
                 cache_enabled = ?, encrypt_enabled = ?, enabled = ?, updated_at = ?, last_error = NULL
             WHERE id = ?",
        )
        .bind(name)
        .bind(provider)
        .bind(encrypted_config)
        .bind(&mount_path)
        .bind(&root_path)
        .bind(root_file_id.as_deref())
        .bind(if cache_enabled { 1i64 } else { 0 })
        .bind(if encrypt_enabled { 1i64 } else { 0 })
        .bind(if enabled { 1i64 } else { 0 })
        .bind(now)
        .bind(id)
        .execute(db.pool())
        .await?;
        record.name = name.to_string();
        record.provider = provider.to_string();
        record.mount_path = mount_path;
        record.root_path = root_path;
        record.root_file_id = root_file_id;
        record.cache_enabled = cache_enabled;
        record.encrypt_enabled = encrypt_enabled;
        record.enabled = enabled;
        record.updated_at = now;
        record.last_error = None;
        self.records
            .write()
            .expect("storage records poisoned")
            .insert(id.to_string(), record.clone());
        let mut providers = self.providers.write().expect("storage providers poisoned");
        providers.remove(id);
        if let Some(instance) = instance {
            providers.insert(id.to_string(), instance);
        }
        drop(providers);
        self.configs
            .write()
            .expect("storage configs poisoned")
            .insert(id.to_string(), config);
        Ok(record)
    }

    pub async fn set_enabled(&self, db: &Db, id: &str, enabled: bool) -> Result<StorageRecord> {
        let mut record = self
            .record(id)
            .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
        if enabled && self.get_provider(id).is_none() {
            let mut config = self
                .config(id)
                .ok_or_else(|| FluxError::Internal("缺少云盘配置".into()))?;
            let instance = Self::build_provider(id, &record.provider, &config, self.http.clone())?;
            instance.refresh_auth().await?;
            merge_credentials(&mut config, instance.export_credentials().await);
            let root_file_id =
                Self::resolve_root_file_id(instance.as_ref(), &record.root_path).await?;
            self.write_config(db, id, &config).await?;
            sqlx::query("UPDATE storages SET root_file_id = ? WHERE id = ?")
                .bind(&root_file_id)
                .bind(id)
                .execute(db.pool())
                .await?;
            record.root_file_id = Some(root_file_id);
            self.configs
                .write()
                .expect("storage configs poisoned")
                .insert(id.to_string(), config);
            self.providers
                .write()
                .expect("storage providers poisoned")
                .insert(id.to_string(), instance);
        }
        if !enabled {
            self.providers
                .write()
                .expect("storage providers poisoned")
                .remove(id);
        }
        sqlx::query("UPDATE storages SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(if enabled { 1i64 } else { 0 })
            .bind(now_ms())
            .bind(id)
            .execute(db.pool())
            .await?;
        record.enabled = enabled;
        self.records
            .write()
            .expect("storage records poisoned")
            .insert(id.to_string(), record.clone());
        Ok(record)
    }

    pub async fn remove(&self, db: &Db, id: &str) -> Result<()> {
        self.providers
            .write()
            .expect("storage providers poisoned")
            .remove(id);
        self.records
            .write()
            .expect("storage records poisoned")
            .remove(id);
        self.configs
            .write()
            .expect("storage configs poisoned")
            .remove(id);
        sqlx::query("DELETE FROM storages WHERE id = ?")
            .bind(id)
            .execute(db.pool())
            .await?;
        Ok(())
    }

    pub async fn touch_error(&self, db: &Db, id: &str, error: Option<String>) {
        let result = sqlx::query("UPDATE storages SET last_error = ?, updated_at = ? WHERE id = ?")
            .bind(error.as_deref())
            .bind(now_ms())
            .bind(id)
            .execute(db.pool())
            .await;
        if let Err(err) = result {
            tracing::warn!("写入云盘状态失败: {err}");
        }
        if let Some(record) = self
            .records
            .write()
            .expect("storage records poisoned")
            .get_mut(id)
        {
            record.last_error = error;
        }
    }

    pub async fn refresh_all(&self, db: &Db) -> Vec<(String, String)> {
        let providers: Vec<(String, Arc<dyn StorageProvider>)> = self
            .providers
            .read()
            .expect("storage providers poisoned")
            .iter()
            .map(|(id, p)| (id.clone(), p.clone()))
            .collect();
        let mut failures = Vec::new();
        for (id, provider) in providers {
            // 有精确到期时间的适配器只在临近到期时续期；没有到期信息的
            // （115/Cookie/本地等）仍做一次轻量授权校验。
            if let Some(remaining) = provider.credential_expiry_secs().await {
                if remaining > 15 * 60 {
                    continue;
                }
            }
            if let Err(err) = provider.refresh_auth().await {
                tracing::warn!(storage = %id, "授权刷新失败: {err}");
                self.touch_error(db, &id, Some(format!("授权续期失败: {err}")))
                    .await;
                failures.push((id, err.to_string()));
                continue;
            }
            if let Err(err) = self.persist_credentials(db, &id).await {
                tracing::warn!(storage = %id, "授权凭证持久化失败: {err}");
                self.touch_error(db, &id, Some(format!("授权凭证保存失败: {err}")))
                    .await;
                failures.push((id, err.to_string()));
                continue;
            }
            self.touch_error(db, &id, None).await;
        }
        failures
    }

    /// 将网页授权得到的新凭证立即合并、校验并持久化到已有云盘。
    ///
    /// 用于“登录成功后自动保存”场景，避免用户关闭弹窗后丢失刚换到的令牌。
    pub async fn apply_credentials(
        &self,
        db: &Db,
        id: &str,
        patch: Value,
    ) -> Result<StorageRecord> {
        let mut record = self
            .record(id)
            .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
        let mut config = self
            .config(id)
            .unwrap_or_else(|| Value::Object(Default::default()));
        merge_credentials(&mut config, Some(patch));
        let instance = Self::build_provider(id, &record.provider, &config, self.http.clone())?;
        instance.refresh_auth().await?;
        merge_credentials(&mut config, instance.export_credentials().await);
        let root_file_id = Self::resolve_root_file_id(instance.as_ref(), &record.root_path).await?;
        self.write_config(db, id, &config).await?;
        sqlx::query(
            "UPDATE storages SET root_file_id = ?, last_error = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(&root_file_id)
        .bind(now_ms())
        .bind(id)
        .execute(db.pool())
        .await?;
        record.root_file_id = Some(root_file_id);
        record.last_error = None;
        record.updated_at = now_ms();
        self.records
            .write()
            .expect("storage records poisoned")
            .insert(id.to_string(), record.clone());
        self.configs
            .write()
            .expect("storage configs poisoned")
            .insert(id.to_string(), config);
        self.providers
            .write()
            .expect("storage providers poisoned")
            .insert(id.to_string(), instance);
        Ok(record)
    }

    /// 把提供者刷新后的凭证（如轮换后的 Refresh Token）加密写回数据库。
    pub async fn persist_credentials(&self, db: &Db, id: &str) -> Result<()> {
        let Some(provider) = self.get_provider(id) else {
            return Ok(());
        };
        let Some(patch) = provider.export_credentials().await else {
            return Ok(());
        };
        let mut config = self
            .config(id)
            .unwrap_or_else(|| Value::Object(Default::default()));
        let before = config.clone();
        merge_credentials(&mut config, Some(patch));
        if config == before {
            return Ok(());
        }
        self.write_config(db, id, &config).await?;
        self.configs
            .write()
            .expect("storage configs poisoned")
            .insert(id.to_string(), config);
        Ok(())
    }

    async fn write_config(&self, db: &Db, id: &str, config: &Value) -> Result<()> {
        let encrypted = self.cipher.encrypt_json(config)?;
        sqlx::query("UPDATE storages SET config = ?, updated_at = ? WHERE id = ?")
            .bind(encrypted)
            .bind(now_ms())
            .bind(id)
            .execute(db.pool())
            .await?;
        Ok(())
    }

    /// 容量查询带内存缓存，避免仪表盘频繁打爆云盘接口。
    pub async fn quota_cached(
        &self,
        id: &str,
        ttl_secs: u64,
    ) -> std::result::Result<Quota, StorageError> {
        {
            let cache = self.quotas.read().expect("quota cache poisoned");
            if let Some((quota, at)) = cache.get(id) {
                if at.elapsed() < Duration::from_secs(ttl_secs.max(10)) {
                    return Ok(*quota);
                }
            }
        }
        let provider = self
            .get_provider(id)
            .ok_or_else(|| StorageError::Auth("云盘未启用或初始化失败".into()))?;
        let quota = provider.quota().await?;
        self.quotas
            .write()
            .expect("quota cache poisoned")
            .insert(id.to_string(), (quota, Instant::now()));
        Ok(quota)
    }

    pub async fn test_connection(
        provider: &str,
        config: &Value,
        http: HttpClient,
    ) -> std::result::Result<(FileMeta, Option<Quota>), StorageError> {
        let instance = Self::build_provider("__test__", provider, config, http)?;
        instance.refresh_auth().await?;
        let meta = instance.get_meta(&instance.root_id()).await?;
        let quota = instance.quota().await.ok();
        Ok((meta, quota))
    }

    /// 前端“添加云盘”表单所需的提供者目录。
    pub fn catalog() -> Vec<ProviderInfo> {
        let text = |name, label, placeholder, required| ProviderField {
            name,
            label,
            kind: "text",
            placeholder,
            required,
            default: None,
        };
        let secret = |name, label, placeholder, required| ProviderField {
            name,
            label,
            kind: "password",
            placeholder,
            required,
            default: None,
        };
        let boolean = |name, label, default| ProviderField {
            name,
            label,
            kind: "bool",
            placeholder: "",
            required: false,
            default: Some(default),
        };
        vec![
            ProviderInfo {
                id: "aliyundrive_open",
                label: "阿里云盘 Open",
                description: "官方开放平台 OAuth2，支持秒传、分片上传与范围下载",
                fields: vec![
                    text("client_id", "Client ID", "开放平台应用 AppKey", true),
                    secret(
                        "client_secret",
                        "Client Secret",
                        "开放平台应用 AppSecret",
                        true,
                    ),
                    secret(
                        "refresh_token",
                        "Refresh Token",
                        "OAuth 授权得到的刷新令牌",
                        true,
                    ),
                    text("drive_id", "Drive ID（可选）", "默认自动获取资源库", false),
                ],
                capabilities: crate::storage::aliyundrive::caps_preview(),
            },
            ProviderInfo {
                id: "pan115",
                label: "115 网盘",
                description: "开放平台扫码授权，支持完整文件操作与大文件上传",
                fields: vec![
                    text(
                        "client_id",
                        "AppID（扫码授权用）",
                        "115 开放平台应用 AppID；填写后可点击下方“扫码授权”",
                        false,
                    ),
                    text(
                        "access_token",
                        "Access Token",
                        "115 开放平台 access_token，扫码成功后自动填入",
                        true,
                    ),
                    secret(
                        "refresh_token",
                        "Refresh Token（可选）",
                        "用于自动续期",
                        false,
                    ),
                    text("root_id", "根目录 ID（可选）", "默认为 0（根目录）", false),
                ],
                capabilities: crate::storage::pan115::caps_preview(),
            },
            ProviderInfo {
                id: "baidupan",
                label: "百度网盘",
                description: "开放平台 OAuth2，支持 MD5 秒传与多线程分片读取",
                fields: vec![
                    text(
                        "app_key",
                        "AppKey（刷新时可选）",
                        "开放平台应用 AppKey",
                        false,
                    ),
                    secret(
                        "secret_key",
                        "SecretKey（刷新时可选）",
                        "开放平台应用 SecretKey",
                        false,
                    ),
                    secret(
                        "refresh_token",
                        "Refresh Token（可选）",
                        "OAuth 授权得到的刷新令牌",
                        false,
                    ),
                    secret(
                        "access_token",
                        "Access Token（可选）",
                        "已有访问令牌，可与 Refresh Token 二选一",
                        false,
                    ),
                    text("root", "根目录（可选）", "默认 /", false),
                ],
                capabilities: crate::storage::baidupan::caps_preview(),
            },
            ProviderInfo {
                id: "tianyi",
                label: "天翼云盘",
                description: "家庭云/个人云，使用网页版 Session 或开放平台 Token",
                fields: vec![
                    secret(
                        "cookie",
                        "Cookie",
                        "登录 cloud.189.cn 后的完整 Cookie",
                        false,
                    ),
                    text(
                        "access_token",
                        "Access Token（可选）",
                        "开放平台令牌，二选一",
                        false,
                    ),
                    text("root_id", "根目录 ID（可选）", "默认为 -11", false),
                ],
                capabilities: crate::storage::tianyi::caps_preview(),
            },
            ProviderInfo {
                id: "webdav",
                label: "WebDAV",
                description: "接入任意标准 WebDAV 服务（含本系统自身）",
                fields: vec![
                    text("url", "服务地址", "https://example.com/dav/", true),
                    text("username", "用户名", "Basic Auth 用户名", false),
                    secret("password", "密码", "Basic Auth 密码", false),
                ],
                capabilities: crate::storage::webdav_client::caps_preview(),
            },
            ProviderInfo {
                id: "s3",
                label: "S3 / 对象存储",
                description: "AWS S3 及 MinIO、R2 等兼容端点，支持路径风格与前缀挂载",
                fields: vec![
                    text(
                        "endpoint",
                        "Endpoint",
                        "https://s3.example.com 或 https://<account>.r2.cloudflarestorage.com",
                        true,
                    ),
                    text("bucket", "Bucket", "存储桶名称", true),
                    text("region", "Region", "默认 us-east-1", false),
                    text("access_key", "Access Key", "AKIA...", false),
                    secret("secret_key", "Secret Key", "对象存储密钥", false),
                    secret(
                        "session_token",
                        "Session Token（可选）",
                        "临时凭证令牌",
                        false,
                    ),
                    text("prefix", "根前缀（可选）", "bucket 内的子目录前缀", false),
                    boolean("path_style", "Path Style（默认开启）", true),
                    boolean("read_only", "只读挂载", false),
                ],
                capabilities: crate::storage::s3::caps_preview(),
            },
            ProviderInfo {
                id: "local",
                label: "本地目录",
                description: "把 NAS 本地文件夹纳入统一命名空间",
                fields: vec![text("path", "目录路径", "/mnt/data 或 D:\\\\data", true)],
                capabilities: crate::storage::local::caps_preview(),
            },
        ]
    }
}

/// 把适配器导出的凭证字段合并进配置对象。
fn merge_credentials(config: &mut Value, patch: Option<Value>) {
    let Some(Value::Object(patch)) = patch else {
        return;
    };
    let Some(map) = config.as_object_mut() else {
        *config = Value::Object(patch);
        return;
    };
    for (key, value) in patch {
        if value.is_null() {
            continue;
        }
        map.insert(key, value);
    }
}

/// 目录名校验：禁止路径分隔符与保留名。
pub fn validate_entry_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FluxError::Invalid("文件名不能为空或为 . / ..".into()));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(FluxError::Invalid("文件名不能包含路径分隔符".into()));
    }
    if name.len() > 255 {
        return Err(FluxError::Invalid("文件名不能超过 255 字节".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::merge_credentials;
    use serde_json::json;

    #[test]
    fn credentials_merge_keeps_other_config() {
        let mut config =
            json!({"client_id": "123456789", "access_token": "old", "read_only": false});
        merge_credentials(
            &mut config,
            Some(json!({"access_token": "new", "refresh_token": "refresh"})),
        );
        assert_eq!(config["access_token"], "new");
        assert_eq!(config["refresh_token"], "refresh");
        assert_eq!(config["client_id"], "123456789");
        assert_eq!(config["read_only"], false);
    }

    #[test]
    fn credentials_merge_ignores_empty_patch() {
        let mut config = json!({"access_token": "old"});
        merge_credentials(&mut config, None);
        assert_eq!(config["access_token"], "old");
    }
}
