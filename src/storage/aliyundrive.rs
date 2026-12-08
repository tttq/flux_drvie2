//! 阿里云盘 Open 协议适配。
//!
//! 覆盖 OAuth2 Refresh Token 续期、文件列表、范围下载、分片上传、秒传（SHA1）、
//! 重命名 / 移动 / 复制 / 回收站删除与容量查询。

use async_trait::async_trait;
use bytes::Bytes;
use chrono::DateTime;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{Mutex as AsyncMutex, OnceCell};

use crate::storage::traits::{
    FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult,
};
use crate::utils::error::StorageError;
use crate::utils::http_client::HttpClient;

const API_BASE: &str = "https://openapi.alipan.com";
const PAGE_LIMIT: u32 = 200;

#[derive(Debug, Deserialize)]
struct AliyunOptions {
    refresh_token: String,
    /// 官方网页登录后刚换到的 access_token；用来避免授权成功后又立刻请求中转刷新。
    #[serde(default)]
    access_token: String,
    /// 与 access_token 配套的有效期（秒）。
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    drive_id: Option<String>,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    /// `web` 表示使用官方网页登录（扫码/短信/账号密码）得到的 refresh_token。
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default)]
    read_only: bool,
}

struct TokenState {
    access_token: String,
    refresh_token: String,
    expires_at: Instant,
}

pub struct AliyunDriveProvider {
    id: String,
    api_base: String,
    client_id: String,
    client_secret: String,
    web_mode: bool,
    read_only: bool,
    root: String,
    http: HttpClient,
    token: Mutex<TokenState>,
    refresh_lock: AsyncMutex<()>,
    drive_id: OnceCell<String>,
    drive_id_override: Option<String>,
    download_cache: Mutex<HashMap<String, (String, Instant)>>,
}

impl AliyunDriveProvider {
    pub fn new(
        id: impl Into<String>,
        options: &serde_json::Value,
        http: HttpClient,
    ) -> StorageResult<Self> {
        let opts: AliyunOptions = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("阿里云盘配置无效: {err}")))?;
        if opts.refresh_token.trim().is_empty() {
            return Err(StorageError::Config("阿里云盘缺少 refresh_token".into()));
        }
        let web_mode = opts.auth_mode.as_deref() == Some("web")
            || (opts.client_id.trim().is_empty() && opts.client_secret.trim().is_empty());
        if !web_mode && (opts.client_id.trim().is_empty() || opts.client_secret.trim().is_empty()) {
            return Err(StorageError::Config(
                "阿里云盘需要 client_id 与 client_secret，或使用官方网页登录授权".into(),
            ));
        }
        let access_token = opts.access_token;
        let expires_at = if access_token.is_empty() {
            Instant::now()
        } else {
            let expires = opts.expires_in.unwrap_or(3600).max(120);
            Instant::now() + Duration::from_secs(expires.saturating_sub(90))
        };
        Ok(Self {
            id: id.into(),
            api_base: opts
                .api_base
                .unwrap_or_else(|| API_BASE.to_string())
                .trim_end_matches('/')
                .to_string(),
            client_id: opts.client_id,
            client_secret: opts.client_secret,
            web_mode,
            read_only: opts.read_only,
            root: opts.root.unwrap_or_else(|| "root".into()),
            http,
            token: Mutex::new(TokenState {
                access_token,
                refresh_token: opts.refresh_token,
                expires_at,
            }),
            refresh_lock: AsyncMutex::new(()),
            drive_id: OnceCell::new(),
            drive_id_override: opts.drive_id,
            download_cache: Mutex::new(HashMap::new()),
        })
    }

    async fn access_token(&self) -> StorageResult<String> {
        {
            let state = self.token.lock().expect("aliyun token poisoned");
            if !state.access_token.is_empty() && state.expires_at > Instant::now() {
                return Ok(state.access_token.clone());
            }
        }
        let _guard = self.refresh_lock.lock().await;
        {
            let state = self.token.lock().expect("aliyun token poisoned");
            if !state.access_token.is_empty() && state.expires_at > Instant::now() {
                return Ok(state.access_token.clone());
            }
        }
        let refresh_token = {
            let state = self.token.lock().expect("aliyun token poisoned");
            state.refresh_token.clone()
        };
        if self.web_mode {
            return self.refresh_web(&refresh_token).await;
        }
        let url = format!("{}/oauth/access_token", self.api_base);
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
            "client_id": self.client_id,
            "client_secret": self.client_secret,
        });
        let resp = self
            .http
            .send(|| self.http.raw().post(&url).json(&body))
            .await?;
        let resp = if resp.status().is_success() {
            resp
        } else {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            return Err(map_api_error(status, &text));
        };
        let payload: RefreshResponse = resp.json().await.map_err(StorageError::from)?;
        let expires = payload.expires_in.unwrap_or(7200).max(120);
        let mut state = self.token.lock().expect("aliyun token poisoned");
        state.access_token = payload.access_token;
        if let Some(new_refresh) = payload.refresh_token {
            if !new_refresh.is_empty() {
                state.refresh_token = new_refresh;
            }
        }
        state.expires_at = Instant::now() + Duration::from_secs(expires.saturating_sub(90));
        Ok(state.access_token.clone())
    }

    /// 网页登录模式：优先通过 OpenList 在线 API 换成开放平台可用的令牌；
    /// 中转不可用时再退回官方网页刷新端点。
    async fn refresh_web(&self, refresh_token: &str) -> StorageResult<String> {
        let proxy = crate::storage::builtin_apps::aliyun_token_proxy();
        let resp = self
            .http
            .raw()
            .get(&proxy)
            .query(&[
                ("refresh_ui", refresh_token),
                ("server_use", "true"),
                ("driver_txt", "alicloud_qr"),
            ])
            .send()
            .await;
        if let Ok(resp) = resp {
            if resp.status().is_success() {
                if let Ok(payload) = resp.json::<RefreshResponse>().await {
                    if !payload.access_token.is_empty() {
                        let expires = payload.expires_in.unwrap_or(7200).max(120);
                        let mut state = self.token.lock().expect("aliyun token poisoned");
                        state.access_token = payload.access_token;
                        if let Some(new_refresh) = payload.refresh_token {
                            if !new_refresh.is_empty() {
                                state.refresh_token = new_refresh;
                            }
                        }
                        state.expires_at =
                            Instant::now() + Duration::from_secs(expires.saturating_sub(90));
                        return Ok(state.access_token.clone());
                    }
                }
            }
        }

        let resp = self
            .http
            .raw()
            .post("https://auth.aliyundrive.com/v2/account/token")
            .json(&json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
            }))
            .send()
            .await?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(map_api_error(status, &text));
        }
        let payload: RefreshResponse = serde_json::from_str(&text).map_err(StorageError::from)?;
        let expires = payload.expires_in.unwrap_or(7200).max(120);
        let mut state = self.token.lock().expect("aliyun token poisoned");
        state.access_token = payload.access_token;
        if let Some(new_refresh) = payload.refresh_token {
            if !new_refresh.is_empty() {
                state.refresh_token = new_refresh;
            }
        }
        state.expires_at = Instant::now() + Duration::from_secs(expires.saturating_sub(90));
        Ok(state.access_token.clone())
    }

    async fn drive_id(&self) -> StorageResult<String> {
        if let Some(id) = &self.drive_id_override {
            return Ok(id.clone());
        }
        if let Some(id) = self.drive_id.get() {
            return Ok(id.clone());
        }
        let info: DriveInfo = self
            .call("/adrive/v1.0/user/getDriveInfo", json!({}))
            .await?;
        let id = info
            .resource_drive_id
            .or(info.default_drive_id)
            .or(info.backup_drive_id)
            .ok_or_else(|| StorageError::Auth("阿里云盘未返回可用 drive_id".into()))?;
        let _ = self.drive_id.set(id.clone());
        Ok(id)
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: Value,
    ) -> StorageResult<T> {
        let url = format!("{}{}", self.api_base, path);
        let mut refreshed = false;
        loop {
            let token = self.access_token().await?;
            let payload = body.clone();
            let resp = self
                .http
                .send(|| {
                    self.http
                        .raw()
                        .post(&url)
                        .bearer_auth(&token)
                        .header("x-canary", "client=web,version=1.0")
                        .json(&payload)
                })
                .await?;
            let status = resp.status().as_u16();
            if status == 401 && !refreshed {
                refreshed = true;
                // 强制过期后重试一次。
                {
                    let mut state = self.token.lock().expect("aliyun token poisoned");
                    state.expires_at = Instant::now();
                    state.access_token.clear();
                }
                continue;
            }
            if !resp.status().is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(map_api_error(status, &text));
            }
            let bytes = resp.bytes().await.map_err(StorageError::from)?;
            return serde_json::from_slice(&bytes).map_err(StorageError::from);
        }
    }

    async fn create_upload(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        pre_hash: Option<&str>,
    ) -> StorageResult<CreateFileResponse> {
        let drive_id = self.drive_id().await?;
        let parts = ((size.saturating_add(crate::storage::manager::UPLOAD_PART_SIZE - 1))
            / crate::storage::manager::UPLOAD_PART_SIZE)
            .max(1);
        let part_list: Vec<Value> = (1..=parts).map(|n| json!({"part_number": n})).collect();
        let mut body = json!({
            "drive_id": drive_id,
            "parent_file_id": parent_id,
            "name": name,
            "type": "file",
            "size": size,
            "check_name_mode": "refuse",
            "part_info_list": part_list,
        });
        if let Some(hash) = pre_hash {
            body["pre_hash"] = json!(hash);
        }
        self.call("/adrive/v1.0/openFile/create", body).await
    }

    async fn upload_parts(
        &self,
        create: &CreateFileResponse,
        size: u64,
        mut data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<()> {
        let part_infos = create.part_info_list.clone().unwrap_or_default();
        if part_infos.is_empty() {
            return Err(StorageError::Api {
                status: 0,
                code: Some("NoUploadUrl".into()),
                message: "阿里云盘未返回上传地址".into(),
            });
        }
        let part_size = crate::storage::manager::UPLOAD_PART_SIZE;
        let mut remaining = size;
        let mut ordered: Vec<_> = part_infos;
        ordered.sort_by_key(|p| p.part_number);
        for part in ordered {
            let want = remaining.min(part_size);
            if want == 0 {
                break;
            }
            let mut buf = vec![0u8; want as usize];
            data.read_exact(&mut buf)
                .await
                .map_err(|err| StorageError::Other(format!("读取上传分片失败: {err}")))?;
            let resp = self
                .http
                .raw()
                .put(&part.upload_url)
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(buf)
                .send()
                .await?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                return Err(map_api_error(status, &text));
            }
            remaining -= want;
        }
        if remaining > 0 {
            return Err(StorageError::Other(format!(
                "上传数据不足，剩余 {remaining} 字节"
            )));
        }
        Ok(())
    }

    async fn complete_upload(&self, create: &CreateFileResponse) -> StorageResult<FileMeta> {
        let drive_id = self.drive_id().await?;
        let _: Value = self
            .call(
                "/adrive/v1.0/openFile/complete",
                json!({
                    "drive_id": drive_id,
                    "file_id": create.file_id,
                    "upload_id": create.upload_id,
                }),
            )
            .await?;
        self.get_meta(&create.file_id).await
    }

    async fn download_url(&self, file_id: &str) -> StorageResult<String> {
        {
            let cache = self
                .download_cache
                .lock()
                .expect("aliyun url cache poisoned");
            if let Some((url, expires)) = cache.get(file_id) {
                if *expires > Instant::now() {
                    return Ok(url.clone());
                }
            }
        }
        let drive_id = self.drive_id().await?;
        let resp: DownloadUrlResponse = self
            .call(
                "/adrive/v1.0/openFile/getDownloadUrl",
                json!({"drive_id": drive_id, "file_id": file_id, "expire_sec": 14400}),
            )
            .await?;
        let mut cache = self
            .download_cache
            .lock()
            .expect("aliyun url cache poisoned");
        cache.insert(
            file_id.to_string(),
            (
                resp.url.clone(),
                Instant::now() + Duration::from_secs(3_600),
            ),
        );
        Ok(resp.url)
    }

    fn to_meta(item: &Item) -> FileMeta {
        let is_dir = item.kind.as_deref() == Some("folder");
        let mut meta = if is_dir {
            FileMeta::directory(
                item.file_id.clone(),
                item.name.clone(),
                item.parent_file_id.clone().unwrap_or_default(),
            )
        } else {
            FileMeta::file(
                item.file_id.clone(),
                item.name.clone(),
                item.parent_file_id.clone().unwrap_or_default(),
                item.size.unwrap_or(0),
            )
        };
        if let Some(created) = item.created_at.as_deref().and_then(parse_iso) {
            meta.created_at = created;
        }
        if let Some(updated) = item.updated_at.as_deref().and_then(parse_iso) {
            meta.modified_at = updated;
        }
        meta.content_hash = item.content_hash.clone();
        meta
    }
}

#[async_trait]
impl StorageProvider for AliyunDriveProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "aliyundrive_open"
    }

    fn root_id(&self) -> String {
        self.root.clone()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            read: true,
            write: !self.read_only,
            range_read: true,
            rapid_upload: !self.read_only,
            server_side_copy: !self.read_only,
            can_move: !self.read_only,
            quota: true,
            sha1: true,
            md5: false,
        }
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        // 刚扫码换到的 access_token 可能仍有很长有效期；先验证，避免立刻再请求中转。
        let has_access = {
            let state = self.token.lock().expect("aliyun token poisoned");
            !state.access_token.is_empty() && state.expires_at > Instant::now()
        };
        if has_access {
            match self.drive_id().await {
                Ok(_) => return Ok(()),
                Err(StorageError::Auth(_)) => {}
                Err(err) => return Err(err),
            }
        }
        {
            let mut state = self.token.lock().expect("aliyun token poisoned");
            state.expires_at = Instant::now();
            state.access_token.clear();
        }
        self.access_token().await?;
        let _ = self.drive_id().await?;
        Ok(())
    }

    async fn credential_expiry_secs(&self) -> Option<u64> {
        let state = self.token.lock().expect("aliyun token poisoned");
        if state.access_token.is_empty() {
            return Some(0);
        }
        Some(
            state
                .expires_at
                .saturating_duration_since(Instant::now())
                .as_secs(),
        )
    }

    async fn export_credentials(&self) -> Option<Value> {
        let state = self.token.lock().expect("aliyun token poisoned");
        if state.refresh_token.is_empty() {
            None
        } else {
            Some(json!({
                "refresh_token": state.refresh_token,
                "access_token": state.access_token,
                "expires_in": state.expires_at.saturating_duration_since(Instant::now()).as_secs(),
            }))
        }
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        let drive_id = self.drive_id().await?;
        let mut items = Vec::new();
        let mut marker: Option<String> = None;
        loop {
            let mut body = json!({
                "drive_id": drive_id,
                "parent_file_id": dir_id,
                "limit": PAGE_LIMIT,
                "order_by": "name",
                "order_direction": "ASC",
                "fields": "*",
            });
            if let Some(marker) = &marker {
                body["marker"] = json!(marker);
            }
            let resp: ListResponse = self.call("/adrive/v1.0/openFile/list", body).await?;
            for item in &resp.items {
                items.push(Self::to_meta(item));
            }
            match resp.next_marker {
                Some(next) if !next.is_empty() => marker = Some(next),
                _ => break,
            }
            if items.len() > 500_000 {
                break;
            }
        }
        items.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        });
        Ok(items)
    }

    async fn get_meta(&self, file_id: &str) -> StorageResult<FileMeta> {
        let drive_id = self.drive_id().await?;
        let item: Item = self
            .call(
                "/adrive/v1.0/openFile/get",
                json!({"drive_id": drive_id, "file_id": file_id}),
            )
            .await?;
        Ok(Self::to_meta(&item))
    }

    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let url = self.download_url(file_id).await?;
        let end = offset.saturating_add(length).saturating_sub(1);
        let resp = self
            .http
            .send(|| {
                self.http
                    .raw()
                    .get(&url)
                    .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"))
            })
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(Bytes::new());
        }
        let resp = HttpClient::ensure_success(resp).await?;
        let data = resp.bytes().await.map_err(StorageError::from)?;
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            return Ok(data);
        }
        let start = offset as usize;
        if start >= data.len() {
            return Ok(Bytes::new());
        }
        let end = (start + length as usize).min(data.len());
        Ok(data.slice(start..end))
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该阿里云盘为只读".into()));
        }
        let drive_id = self.drive_id().await?;
        let item: Item = self
            .call(
                "/adrive/v1.0/openFile/create",
                json!({
                    "drive_id": drive_id,
                    "parent_file_id": parent_id,
                    "name": name,
                    "type": "folder",
                    "check_name_mode": "refuse",
                }),
            )
            .await?;
        let mut meta = Self::to_meta(&item);
        meta.is_dir = true;
        Ok(meta)
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该阿里云盘为只读".into()));
        }
        let create = self.create_upload(parent_id, name, size, None).await?;
        self.upload_parts(&create, size, data).await?;
        self.complete_upload(&create).await
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该阿里云盘为只读".into()));
        }
        let drive_id = self.drive_id().await?;
        let _: Value = self
            .call(
                "/adrive/v1.0/openFile/recyclebin/trash",
                json!({"drive_id": drive_id, "file_id": file_id}),
            )
            .await?;
        self.download_cache
            .lock()
            .expect("aliyun url cache poisoned")
            .remove(file_id);
        Ok(())
    }

    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该阿里云盘为只读".into()));
        }
        let drive_id = self.drive_id().await?;
        let mut body = json!({
            "drive_id": drive_id,
            "file_id": file_id,
            "to_parent_file_id": target_parent_id,
        });
        if let Some(name) = new_name {
            body["new_name"] = json!(name);
        }
        let _: Value = self.call("/adrive/v1.0/openFile/move", body).await?;
        self.get_meta(file_id).await
    }

    async fn copy_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该阿里云盘为只读".into()));
        }
        let drive_id = self.drive_id().await?;
        let mut body = json!({
            "drive_id": drive_id,
            "file_id": file_id,
            "to_parent_file_id": target_parent_id,
            "check_name_mode": "refuse",
        });
        if let Some(name) = new_name {
            body["new_name"] = json!(name);
        }
        let result: CopyResponse = self.call("/adrive/v1.0/openFile/copy", body).await?;
        let new_id = result.file_id.unwrap_or_else(|| file_id.to_string());
        self.get_meta(&new_id).await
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
        match self
            .create_upload(parent_id, name, size, Some(content_hash))
            .await
        {
            Ok(create) => {
                if create.rapid_upload {
                    Ok(Some(create.file_id))
                } else {
                    Ok(None)
                }
            }
            Err(StorageError::AlreadyExists(_)) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn quota(&self) -> StorageResult<Quota> {
        let info: DriveInfo = self
            .call("/adrive/v1.0/user/getDriveInfo", json!({}))
            .await?;
        match info.quota {
            Some(q) => Ok(Quota {
                total: q.total_size,
                used: q.used_size,
            }),
            None => Err(StorageError::Unsupported("阿里云盘未返回容量信息".into())),
        }
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        let state = self.token.lock().expect("aliyun token poisoned");
        Box::new(Self {
            id: self.id.clone(),
            api_base: self.api_base.clone(),
            client_id: self.client_id.clone(),
            client_secret: self.client_secret.clone(),
            web_mode: self.web_mode,
            read_only: self.read_only,
            root: self.root.clone(),
            http: self.http.clone(),
            token: Mutex::new(TokenState {
                access_token: state.access_token.clone(),
                refresh_token: state.refresh_token.clone(),
                expires_at: state.expires_at,
            }),
            refresh_lock: AsyncMutex::new(()),
            drive_id: {
                let cell = OnceCell::new();
                if let Some(id) = self.drive_id.get() {
                    let _ = cell.set(id.clone());
                }
                cell
            },
            drive_id_override: self.drive_id_override.clone(),
            download_cache: Mutex::new(HashMap::new()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PerformanceConfig;

    #[test]
    fn web_mode_allows_empty_client_credentials() {
        let http = HttpClient::new(&PerformanceConfig::default(), 0).expect("http client");
        let provider =
            AliyunDriveProvider::new("test", &json!({"refresh_token": "web-refresh-token"}), http)
                .expect("web mode provider");
        assert!(provider.web_mode);
        assert_eq!(provider.api_base, API_BASE);
    }

    #[test]
    fn open_mode_still_requires_client_credentials() {
        let http = HttpClient::new(&PerformanceConfig::default(), 0).expect("http client");
        let err = AliyunDriveProvider::new(
            "test",
            &json!({"refresh_token": "r", "client_id": "only-id"}),
            http,
        )
        .err()
        .expect("missing secret should fail");
        assert!(err.to_string().contains("client_secret"));
    }

    #[test]
    fn web_mode_keeps_fresh_access_token_without_immediate_refresh() {
        let http = HttpClient::new(&PerformanceConfig::default(), 0).expect("http client");
        let provider = AliyunDriveProvider::new(
            "test",
            &json!({
                "refresh_token": "web-refresh-token",
                "access_token": "fresh-access-token",
                "expires_in": 7200
            }),
            http,
        )
        .expect("web mode provider");
        let state = provider.token.lock().expect("token state");
        assert_eq!(state.access_token, "fresh-access-token");
        assert!(state.expires_at > Instant::now());
    }
}

#[derive(Debug, Deserialize)]
struct RefreshResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
struct DriveInfo {
    #[serde(default)]
    default_drive_id: Option<String>,
    #[serde(default)]
    resource_drive_id: Option<String>,
    #[serde(default)]
    backup_drive_id: Option<String>,
    #[serde(default)]
    quota: Option<QuotaInfo>,
}

#[derive(Debug, Deserialize, Default)]
struct QuotaInfo {
    #[serde(default)]
    total_size: u64,
    #[serde(default)]
    used_size: u64,
}

#[derive(Debug, Deserialize, Default, Clone)]
struct Item {
    #[serde(default)]
    file_id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    content_hash: Option<String>,
    #[serde(default)]
    parent_file_id: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ListResponse {
    #[serde(default)]
    items: Vec<Item>,
    #[serde(default)]
    next_marker: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct CreateFileResponse {
    #[serde(default)]
    file_id: String,
    #[serde(default)]
    upload_id: String,
    #[serde(default)]
    rapid_upload: bool,
    #[serde(default)]
    part_info_list: Option<Vec<PartInfo>>,
}

#[derive(Debug, Deserialize, Default, Clone)]
struct PartInfo {
    #[serde(default)]
    part_number: u32,
    #[serde(default)]
    upload_url: String,
}

#[derive(Debug, Deserialize)]
struct DownloadUrlResponse {
    url: String,
}

#[derive(Debug, Deserialize)]
struct CopyResponse {
    #[serde(default)]
    file_id: Option<String>,
}

fn parse_iso(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc3339(value).ok().map(|dt| {
        let ts = dt.timestamp();
        if ts >= 0 {
            UNIX_EPOCH + Duration::from_secs(ts as u64)
        } else {
            UNIX_EPOCH
        }
    })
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
        md5: false,
    }
}

fn map_api_error(status: u16, body: &str) -> StorageError {
    let trimmed: String = body.chars().take(800).collect();
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| v.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let message = parsed
        .as_ref()
        .and_then(|v| v.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or(&trimmed)
        .to_string();
    if code.contains("AccessToken") || status == 401 {
        return StorageError::Auth(format!("{code}: {message}"));
    }
    // 阿里云盘最常见的“网页登录后仍用不了”：登录态拿到的是网页令牌，
    // 没有经过开放平台 OAuth 授权，调用 openapi.alipan.com 会被拒绝。
    if status == 403
        && (message.contains("access by oauth")
            || message.contains("not authorized to operate on the specified APIs"))
    {
        return StorageError::Auth(
            "阿里云盘拒绝访问：当前登录令牌没有开放平台 OAuth 授权（Forbidden / access by oauth）。\
             请在阿里云盘开放平台注册应用并填写 client_id、client_secret 后授权，\
             或改用 OpenList 把阿里云盘挂成 WebDAV 再接入 FluxDrive"
                .into(),
        );
    }
    if code.contains("NotFound") || status == 404 {
        return StorageError::NotFound(message);
    }
    if code.contains("AlreadyExists") || code.contains("Exist") || status == 409 {
        return StorageError::AlreadyExists(message);
    }
    if code.contains("Throttling") || code.contains("TooManyRequests") || status == 429 {
        return StorageError::RateLimited {
            message,
            retry_after: None,
        };
    }
    StorageError::Api {
        status,
        code: (!code.is_empty()).then_some(code),
        message,
    }
}
