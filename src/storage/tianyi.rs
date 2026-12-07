//! 天翼云盘（189）适配。
//!
//! 支持网页版 Session Cookie 与开放平台 AccessToken 两种凭证；文件 ID 统一映射为
//! 绝对路径，目录 ID 通过逐级列目录解析，重启后仍可恢复。

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncRead;

use crate::storage::traits::{
    FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult,
};
use crate::utils::error::StorageError;
use crate::utils::http_client::HttpClient;

const API_BASE: &str = "https://cloud.189.cn/api";

#[derive(Debug, serde::Deserialize)]
struct TianyiOptions {
    #[serde(default)]
    cookie: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    root_id: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    read_only: bool,
}

pub struct TianyiProvider {
    id: String,
    http: HttpClient,
    api_base: String,
    cookie: String,
    access_token: String,
    read_only: bool,
    root_id: String,
    cache: Mutex<HashMap<String, (Vec<FileMeta>, Instant)>>,
}

impl TianyiProvider {
    pub fn new(
        id: impl Into<String>,
        options: &serde_json::Value,
        http: HttpClient,
    ) -> StorageResult<Self> {
        let opts: TianyiOptions = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("天翼云盘配置无效: {err}")))?;
        if opts.cookie.trim().is_empty() && opts.access_token.trim().is_empty() {
            return Err(StorageError::Config(
                "天翼云盘需要 cookie 或 access_token".into(),
            ));
        }
        Ok(Self {
            id: id.into(),
            http,
            api_base: opts
                .api_base
                .unwrap_or_else(|| API_BASE.to_string())
                .trim_end_matches('/')
                .to_string(),
            cookie: opts.cookie,
            access_token: opts.access_token,
            read_only: opts.read_only,
            root_id: opts.root_id.unwrap_or_else(|| "-11".into()),
            cache: Mutex::new(HashMap::new()),
        })
    }

    fn auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder.header("Accept", "application/json;charset=UTF-8");
        if !self.cookie.is_empty() {
            builder = builder.header(reqwest::header::COOKIE, &self.cookie);
        }
        if !self.access_token.is_empty() {
            builder = builder.header("AccessToken", &self.access_token);
        }
        builder
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> StorageResult<Value> {
        let url = format!("{}{}", self.api_base, path);
        let query = query.to_vec();
        let resp = self
            .http
            .send(|| self.auth(self.http.raw().get(&url).query(&query)))
            .await?;
        self.parse(resp).await
    }

    async fn post_form(&self, path: &str, form: Vec<(String, String)>) -> StorageResult<Value> {
        let url = format!("{}{}", self.api_base, path);
        let resp = self
            .http
            .send(|| self.auth(self.http.raw().post(&url).form(&form)))
            .await?;
        self.parse(resp).await
    }

    async fn parse(&self, resp: reqwest::Response) -> StorageResult<Value> {
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(StorageError::Auth("天翼云盘登录状态失效".into()));
        }
        let resp = HttpClient::ensure_success(resp).await?;
        let text = resp.text().await.map_err(StorageError::from)?;
        let payload: Value = serde_json::from_str(&text).map_err(|_| StorageError::Api {
            status,
            code: None,
            message: format!(
                "天翼云盘返回非 JSON: {}",
                text.chars().take(200).collect::<String>()
            ),
        })?;
        if let Some(code) = payload
            .get("errorCode")
            .or_else(|| payload.get("res_code"))
            .and_then(|v| v.as_str())
        {
            if code != "0" && !code.is_empty() {
                let message = payload
                    .get("errorMsg")
                    .or_else(|| payload.get("res_message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("天翼云盘接口失败")
                    .to_string();
                return Err(match code {
                    "SessionInvalid" | "UserInvalid" | "InvalidSessionKey" => {
                        StorageError::Auth(message)
                    }
                    "FileAlreadyExists" => StorageError::AlreadyExists(message),
                    "FileNotFound" => StorageError::NotFound(message),
                    _ => StorageError::Api {
                        status,
                        code: Some(code.to_string()),
                        message,
                    },
                });
            }
        }
        Ok(payload)
    }

    async fn list_folder(&self, folder_id: &str) -> StorageResult<Vec<FileMeta>> {
        let mut page = 1u32;
        let mut items = Vec::new();
        loop {
            let payload = self
                .get_json(
                    "/open/file/listFiles.action",
                    &[
                        ("folderId", folder_id.to_string()),
                        ("pageNum", page.to_string()),
                        ("pageSize", "1000".into()),
                        ("mediaType", "0".into()),
                        ("iconOption", "1".into()),
                        ("orderBy", "lastOpTime".into()),
                        ("descending", "true".into()),
                    ],
                )
                .await?;
            let ao = payload.get("fileListAO").unwrap_or(&payload);
            let folders = ao
                .get("folderList")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let files = ao
                .get("fileList")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for folder in &folders {
                if let Some(meta) = folder_to_meta(folder) {
                    items.push(meta);
                }
            }
            for file in &files {
                if let Some(meta) = file_to_meta(file) {
                    items.push(meta);
                }
            }
            let count = ao
                .get("count")
                .and_then(|v| v.as_u64())
                .unwrap_or(items.len() as u64);
            if items.len() as u64 >= count || (folders.is_empty() && files.is_empty()) {
                break;
            }
            page += 1;
            if page > 1000 {
                break;
            }
        }
        Ok(items)
    }

    async fn resolve(&self, path: &str) -> StorageResult<(String, FileMeta)> {
        if path == "/" || path.is_empty() {
            return Ok((self.root_id.clone(), FileMeta::directory("/", "/", "/")));
        }
        let mut current_id = self.root_id.clone();
        let mut current_path = String::new();
        let mut last = None;
        for segment in path.trim_matches('/').split('/') {
            if segment.is_empty() {
                continue;
            }
            let items = self.list_folder(&current_id).await?;
            let found = items
                .into_iter()
                .find(|item| item.name == segment)
                .ok_or_else(|| StorageError::NotFound(format!("路径不存在: {path}")))?;
            current_path.push('/');
            current_path.push_str(segment);
            let mut meta = found;
            let id = meta.file_id.clone();
            meta.file_id = current_path.clone();
            meta.parent_id = parent_path(&current_path);
            last = Some(meta);
            current_id = id;
        }
        let meta = last.unwrap_or_else(|| FileMeta::directory("/", "/", "/"));
        Ok((current_id, meta))
    }

    async fn ensure_writable(&self) -> StorageResult<()> {
        if self.read_only {
            Err(StorageError::PermissionDenied("该天翼云盘为只读".into()))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl StorageProvider for TianyiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "tianyi"
    }

    fn root_id(&self) -> String {
        "/".into()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        caps_preview()
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        self.list_folder(&self.root_id).await.map(|_| ())
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        {
            let cache = self.cache.lock().expect("tianyi cache poisoned");
            if let Some((items, at)) = cache.get(dir_id) {
                if at.elapsed() < Duration::from_secs(3) {
                    return Ok(items.clone());
                }
            }
        }
        let (folder_id, _) = self.resolve(dir_id).await?;
        let mut items = self.list_folder(&folder_id).await?;
        let parent = dir_id.to_string();
        for item in &mut items {
            let name = item.name.clone();
            item.file_id = if parent == "/" {
                format!("/{name}")
            } else {
                format!("{}/{}", parent.trim_end_matches('/'), name)
            };
            item.parent_id = parent.clone();
        }
        items.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        });
        self.cache
            .lock()
            .expect("tianyi cache poisoned")
            .insert(dir_id.to_string(), (items.clone(), Instant::now()));
        Ok(items)
    }

    async fn get_meta(&self, file_id: &str) -> StorageResult<FileMeta> {
        let (_, meta) = self.resolve(file_id).await?;
        Ok(meta)
    }

    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let (fid, _) = self.resolve(file_id).await?;
        let payload = self
            .get_json("/open/file/getFileDownloadUrl.action", &[("fileId", fid)])
            .await?;
        let url = payload
            .get("fileDownloadUrl")
            .or_else(|| payload.get("downloadUrl"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| StorageError::Other("天翼云盘未返回下载地址".into()))?;
        let end = offset.saturating_add(length).saturating_sub(1);
        let resp = self
            .http
            .send(|| {
                self.auth(
                    self.http
                        .raw()
                        .get(url)
                        .header(reqwest::header::RANGE, format!("bytes={offset}-{end}")),
                )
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
        self.ensure_writable().await?;
        let (fid, _) = self.resolve(parent_id).await?;
        self.post_form(
            "/open/file/createFolder.action",
            vec![
                ("parentId".into(), fid),
                ("folderName".into(), name.to_string()),
            ],
        )
        .await?;
        self.cache
            .lock()
            .expect("tianyi cache poisoned")
            .remove(parent_id);
        Ok(FileMeta::directory(
            join_path(parent_id, name),
            name,
            parent_id,
        ))
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable().await?;
        let (fid, _) = self.resolve(parent_id).await?;
        // 先创建上传会话，再把数据流写入会话地址，最后提交。
        let session = self
            .get_json(
                "/open/upload/createUploadFile.action",
                &[
                    ("parentId", fid.clone()),
                    ("fileName", name.to_string()),
                    ("fileSize", size.to_string()),
                    ("lazyCheck", "1".into()),
                ],
            )
            .await?;
        let upload_id = session
            .get("uploadFileId")
            .or_else(|| session.get("uploadId"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| StorageError::Other("天翼云盘未返回上传会话 ID".into()))?
            .to_string();
        let upload_url = session
            .get("fileUploadUrl")
            .or_else(|| session.get("uploadUrl"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| {
                StorageError::Unsupported("天翼云盘未返回上传地址，无法上传文件".into())
            })?;
        {
            let stream = tokio_util::io::ReaderStream::new(data);
            let builder = self
                .http
                .raw()
                .put(upload_url)
                .header(reqwest::header::CONTENT_LENGTH, size)
                .body(reqwest::Body::wrap_stream(stream));
            let resp = self.http.send_once(self.auth(builder)).await?;
            HttpClient::ensure_success(resp).await?;
        }
        self.post_form(
            "/open/upload/commitUploadFile.action",
            vec![("uploadFileId".into(), upload_id)],
        )
        .await?;
        self.cache
            .lock()
            .expect("tianyi cache poisoned")
            .remove(parent_id);
        let path = join_path(parent_id, name);
        let mut meta = FileMeta::file(path, name, parent_id, size);
        meta.content_hash = None;
        Ok(meta)
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        self.ensure_writable().await?;
        let (fid, _) = self.resolve(file_id).await?;
        self.post_form("/open/file/deleteFile.action", vec![("fileId".into(), fid)])
            .await?;
        self.cache
            .lock()
            .expect("tianyi cache poisoned")
            .remove(&parent_path(file_id));
        Ok(())
    }

    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable().await?;
        let (fid, meta) = self.resolve(file_id).await?;
        let (pid, _) = self.resolve(target_parent_id).await?;
        self.post_form(
            "/open/file/moveFile.action",
            vec![
                ("fileId".into(), fid.clone()),
                ("targetFolderId".into(), pid),
            ],
        )
        .await?;
        let name = new_name
            .map(ToString::to_string)
            .unwrap_or_else(|| meta.name.clone());
        if let Some(new_name) = new_name {
            self.post_form(
                "/open/file/renameFile.action",
                vec![
                    ("fileId".into(), fid),
                    ("destFileName".into(), new_name.to_string()),
                ],
            )
            .await?;
        }
        self.cache
            .lock()
            .expect("tianyi cache poisoned")
            .remove(&parent_path(file_id));
        self.cache
            .lock()
            .expect("tianyi cache poisoned")
            .remove(target_parent_id);
        let mut out = meta;
        out.name = name;
        out.file_id = join_path(target_parent_id, &out.name);
        out.parent_id = target_parent_id.to_string();
        Ok(out)
    }

    async fn quota(&self) -> StorageResult<Quota> {
        let payload = match self.get_json("/portal/getUserSizeInfo.action", &[]).await {
            Ok(value) => value,
            Err(_) => self.get_json("/open/file/getUserInfo.action", &[]).await?,
        };
        let total = payload
            .get("diskSize")
            .or_else(|| payload.get("totalSize"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let used = payload
            .get("usedSize")
            .or_else(|| payload.get("used"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if total == 0 {
            Err(StorageError::Unsupported("天翼云盘未返回容量信息".into()))
        } else {
            Ok(Quota { total, used })
        }
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        Box::new(Self {
            id: self.id.clone(),
            http: self.http.clone(),
            api_base: self.api_base.clone(),
            cookie: self.cookie.clone(),
            access_token: self.access_token.clone(),
            read_only: self.read_only,
            root_id: self.root_id.clone(),
            cache: Mutex::new(HashMap::new()),
        })
    }
}

fn folder_to_meta(item: &Value) -> Option<FileMeta> {
    let name = item.get("name").and_then(|v| v.as_str())?.to_string();
    let id = item
        .get("id")
        .or_else(|| item.get("folderId"))
        .and_then(|v| v.as_str())?
        .to_string();
    let mut meta = FileMeta::directory(id, name, "");
    if let Some(modified) = extract_time(item) {
        meta.modified_at = modified;
    }
    Some(meta)
}

fn file_to_meta(item: &Value) -> Option<FileMeta> {
    let name = item.get("name").and_then(|v| v.as_str())?.to_string();
    let id = item
        .get("id")
        .or_else(|| item.get("fileId"))
        .and_then(|v| v.as_str())?
        .to_string();
    let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut meta = FileMeta::file(id, name, "", size);
    if let Some(modified) = extract_time(item) {
        meta.modified_at = modified;
    }
    meta.content_hash = item
        .get("md5")
        .or_else(|| item.get("fileMd5"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    Some(meta)
}

fn extract_time(item: &Value) -> Option<SystemTime> {
    let raw = item
        .get("lastOpTime")
        .or_else(|| item.get("modified"))
        .or_else(|| item.get("createDate"))?;
    if let Some(text) = raw.as_str() {
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S") {
            return Some(UNIX_EPOCH + Duration::from_secs(dt.and_utc().timestamp().max(0) as u64));
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
            return Some(UNIX_EPOCH + Duration::from_secs(dt.timestamp().max(0) as u64));
        }
    }
    raw.as_i64().and_then(|secs| {
        if secs > 0 {
            Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
        } else {
            None
        }
    })
}

fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{}/{}", parent.trim_end_matches('/'), name)
    }
}

/// 前端目录展示用能力预览。
pub fn caps_preview() -> ProviderCapabilities {
    ProviderCapabilities {
        read: true,
        write: true,
        range_read: true,
        rapid_upload: false,
        server_side_copy: false,
        can_move: true,
        quota: true,
        sha1: false,
        md5: true,
    }
}
