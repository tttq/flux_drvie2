//! 115 网盘开放平台适配。
//!
//! 账号凭证使用 Access Token（可选 Refresh Token 自动续期），文件 ID 统一映射为
//! 绝对路径，保证重启后仍可通过逐级列目录恢复元数据。

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::storage::traits::{
    FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult,
};
use crate::utils::error::StorageError;
use crate::utils::http_client::HttpClient;

const API_BASE: &str = "https://proapi.115.com";

#[derive(Debug, serde::Deserialize)]
struct Pan115Options {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    root_id: Option<String>,
    #[serde(default)]
    read_only: bool,
}

pub struct Pan115Provider {
    id: String,
    http: HttpClient,
    access_token: Mutex<String>,
    refresh_token: Mutex<String>,
    read_only: bool,
    root_cid: String,
    cache: Mutex<HashMap<String, CacheEntry>>,
}

struct CacheEntry {
    items: Vec<FileMeta>,
    at: Instant,
}

impl Pan115Provider {
    pub fn new(
        id: impl Into<String>,
        options: &serde_json::Value,
        http: HttpClient,
    ) -> StorageResult<Self> {
        let opts: Pan115Options = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("115 网盘配置无效: {err}")))?;
        if opts.access_token.trim().is_empty() && opts.refresh_token.trim().is_empty() {
            return Err(StorageError::Config(
                "115 网盘需要 access_token 或 refresh_token".into(),
            ));
        }
        Ok(Self {
            id: id.into(),
            http,
            access_token: Mutex::new(opts.access_token),
            refresh_token: Mutex::new(opts.refresh_token),
            read_only: opts.read_only,
            root_cid: opts.root_id.unwrap_or_else(|| "0".into()),
            cache: Mutex::new(HashMap::new()),
        })
    }

    async fn token(&self) -> StorageResult<String> {
        let current = self
            .access_token
            .lock()
            .expect("115 token poisoned")
            .clone();
        if !current.is_empty() {
            return Ok(current);
        }
        self.refresh().await
    }

    async fn refresh(&self) -> StorageResult<String> {
        let refresh_token = self
            .refresh_token
            .lock()
            .expect("115 token poisoned")
            .clone();
        if refresh_token.is_empty() {
            return Err(StorageError::Auth(
                "115 网盘 access_token 失效且缺少 refresh_token".into(),
            ));
        }
        let url = "https://passportapi.115.com/open/refreshToken";
        let resp = self
            .http
            .send(|| {
                self.http
                    .raw()
                    .post(url)
                    .form(&[("refresh_token", refresh_token.as_str())])
            })
            .await?;
        let resp = HttpClient::ensure_success(resp).await?;
        let payload: Value = resp.json().await.map_err(StorageError::from)?;
        let token = payload
            .get("access_token")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .ok_or_else(|| StorageError::Auth("115 刷新令牌失败".into()))?;
        *self.access_token.lock().expect("115 token poisoned") = token.clone();
        if let Some(new_refresh) = payload.get("refresh_token").and_then(|v| v.as_str()) {
            *self.refresh_token.lock().expect("115 token poisoned") = new_refresh.to_string();
        }
        Ok(token)
    }

    async fn api_get(&self, path: &str, query: &[(&str, String)]) -> StorageResult<Value> {
        let url = format!("{}{}", API_BASE, path);
        let token = self.token().await?;
        let query = query.to_vec();
        let resp = self
            .http
            .send(|| {
                let builder = self.http.raw().get(&url).bearer_auth(&token).query(&query);
                builder
            })
            .await?;
        self.parse_response(resp).await
    }

    async fn api_post_form(&self, path: &str, form: Vec<(String, String)>) -> StorageResult<Value> {
        let url = format!("{}{}", API_BASE, path);
        let token = self.token().await?;
        let resp = self
            .http
            .send(|| self.http.raw().post(&url).bearer_auth(&token).form(&form))
            .await?;
        self.parse_response(resp).await
    }

    async fn parse_response(&self, resp: reqwest::Response) -> StorageResult<Value> {
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            // 尝试刷新一次（清除 access token）。
            *self.access_token.lock().expect("115 token poisoned") = String::new();
            return Err(StorageError::Auth("115 网盘令牌失效".into()));
        }
        let resp = HttpClient::ensure_success(resp).await?;
        let payload: Value = resp.json().await.map_err(StorageError::from)?;
        if payload.get("state").and_then(|v| v.as_bool()) == Some(false) {
            let message = payload
                .get("error")
                .or_else(|| payload.get("errmsg"))
                .or_else(|| payload.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("115 接口返回失败")
                .to_string();
            if message.contains("登录") || message.contains("token") || message.contains("授权")
            {
                return Err(StorageError::Auth(message));
            }
            return Err(StorageError::Api {
                status,
                code: payload.get("errno").map(|v| v.to_string()),
                message,
            });
        }
        Ok(payload)
    }

    async fn list_cid(&self, cid: &str) -> StorageResult<Vec<FileMeta>> {
        let mut offset = 0u32;
        let limit = 200u32;
        let mut items = Vec::new();
        loop {
            let payload = self
                .api_get(
                    "/open/ufile/files",
                    &[
                        ("cid", cid.to_string()),
                        ("limit", limit.to_string()),
                        ("offset", offset.to_string()),
                        ("show_dir", "1".into()),
                        ("aid", "1".into()),
                        ("o", "user_ptime".into()),
                        ("asc", "0".into()),
                    ],
                )
                .await?;
            let data = payload
                .get("data")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for item in &data {
                if let Some(meta) = parse_item(item) {
                    items.push(meta);
                }
            }
            let count = payload
                .get("count")
                .and_then(|v| v.as_u64())
                .unwrap_or(items.len() as u64);
            offset += data.len() as u32;
            if data.is_empty() || offset as u64 >= count {
                break;
            }
        }
        Ok(items)
    }

    async fn resolve(&self, path: &str) -> StorageResult<(String, FileMeta)> {
        if path == "/" || path.is_empty() {
            let meta = FileMeta::directory("/", "/", "/");
            return Ok((self.root_cid.clone(), meta));
        }
        let mut cid = self.root_cid.clone();
        let mut current_path = String::new();
        let mut last_meta = None;
        for segment in path.trim_matches('/').split('/') {
            if segment.is_empty() {
                continue;
            }
            let items = self.list_cid(&cid).await?;
            let found = items
                .into_iter()
                .find(|item| item.name == segment)
                .ok_or_else(|| StorageError::NotFound(format!("路径不存在: {path}")))?;
            current_path.push('/');
            current_path.push_str(segment);
            let fid = found.file_id.clone();
            let mut meta = found;
            meta.file_id = current_path.clone();
            meta.parent_id = if current_path == "/" {
                "/".into()
            } else {
                let idx = current_path.rfind('/').unwrap_or(0);
                if idx == 0 {
                    "/".to_string()
                } else {
                    current_path[..idx].to_string()
                }
            };
            last_meta = Some(meta);
            cid = fid;
        }
        let meta = last_meta.unwrap_or_else(|| FileMeta::directory("/", "/", "/"));
        Ok((cid, meta))
    }

    async fn ensure_writable(&self) -> StorageResult<()> {
        if self.read_only {
            Err(StorageError::PermissionDenied("该 115 网盘为只读".into()))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl StorageProvider for Pan115Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "pan115"
    }

    fn root_id(&self) -> String {
        "/".into()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        caps_preview()
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        // 若配置的是长期 access_token，可直接用列目录验证；只有鉴权失败才走 refresh_token。
        let current = self
            .access_token
            .lock()
            .expect("115 token poisoned")
            .clone();
        if !current.is_empty() {
            match self.list_cid(&self.root_cid).await {
                Ok(_) => return Ok(()),
                Err(StorageError::Auth(_)) => {}
                Err(err) => return Err(err),
            }
        }
        *self.access_token.lock().expect("115 token poisoned") = String::new();
        let token = self.refresh().await?;
        *self.access_token.lock().expect("115 token poisoned") = token;
        self.list_cid(&self.root_cid).await?;
        Ok(())
    }

    async fn export_credentials(&self) -> Option<Value> {
        let access_token = self
            .access_token
            .lock()
            .expect("115 token poisoned")
            .clone();
        let refresh_token = self
            .refresh_token
            .lock()
            .expect("115 token poisoned")
            .clone();
        if access_token.is_empty() && refresh_token.is_empty() {
            return None;
        }
        Some(json!({
            "access_token": access_token,
            "refresh_token": refresh_token,
        }))
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        {
            let cache = self.cache.lock().expect("115 cache poisoned");
            if let Some(entry) = cache.get(dir_id) {
                if entry.at.elapsed() < Duration::from_secs(3) {
                    return Ok(entry.items.clone());
                }
            }
        }
        let (cid, _) = self.resolve(dir_id).await?;
        let mut items = self.list_cid(&cid).await?;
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
        self.cache.lock().expect("115 cache poisoned").insert(
            dir_id.to_string(),
            CacheEntry {
                items: items.clone(),
                at: Instant::now(),
            },
        );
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
        let parent = parent_path(file_id);
        let name = last_segment(file_id);
        let (parent_cid, _) = self.resolve(&parent).await?;
        let items = self.list_cid(&parent_cid).await?;
        let _item = items
            .into_iter()
            .find(|item| item.name == name)
            .ok_or_else(|| StorageError::NotFound(file_id.to_string()))?;
        let pick_code = self
            .pick_code(file_id)
            .await?
            .ok_or_else(|| StorageError::Other("115 缺少 pick_code，无法生成下载地址".into()))?;
        let payload = self
            .api_get("/open/ufile/downurl", &[("pick_code", pick_code)])
            .await?;
        let url = extract_download_url(&payload)
            .ok_or_else(|| StorageError::Other("115 未返回下载地址".into()))?;
        let end = offset.saturating_add(length).saturating_sub(1);
        let resp = self
            .http
            .send(|| {
                self.http
                    .raw()
                    .get(&url)
                    .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"))
                    .header(reqwest::header::USER_AGENT, "Mozilla/5.0 flux_drive2")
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
        let (pid, _) = self.resolve(parent_id).await?;
        let payload = self
            .api_post_form(
                "/open/ufile/mkdir",
                vec![("pid".into(), pid), ("cname".into(), name.to_string())],
            )
            .await?;
        let cid = payload
            .get("cid")
            .or_else(|| payload.get("data").and_then(|d| d.get("cid")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut meta = FileMeta::directory(join_path(parent_id, name), name, parent_id);
        if !cid.is_empty() {
            // 保存真实 cid 以便后续列目录。
            meta.file_id = join_path(parent_id, name);
        }
        Ok(meta)
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        mut data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable().await?;
        let (pid, _) = self.resolve(parent_id).await?;
        let temp = std::env::temp_dir().join(format!("flux115-{}", uuid::Uuid::new_v4()));
        let mut file = tokio::fs::File::create(&temp).await?;
        let mut buf = vec![0u8; 1024 * 1024];
        let copy_result: std::io::Result<()> = async {
            loop {
                let n = data.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).await?;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(err) = copy_result {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(StorageError::Io(err));
        }
        let token = self.token().await?;
        let url = format!("{}/open/ufile/upload", API_BASE);
        let part = reqwest::multipart::Part::stream_with_length(
            reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(
                tokio::fs::File::open(&temp).await?,
            )),
            size,
        )
        .file_name(name.to_string());
        let form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("pid", pid)
            .text("filename", name.to_string());
        let resp = self
            .http
            .raw()
            .post(&url)
            .bearer_auth(token)
            .multipart(form)
            .send()
            .await;
        let _ = tokio::fs::remove_file(&temp).await;
        let resp = resp.map_err(StorageError::from)?;
        let payload = self.parse_response(resp).await?;
        let meta = payload
            .get("data")
            .and_then(parse_item)
            .map(|mut m| {
                m.file_id = join_path(parent_id, name);
                m.parent_id = parent_id.to_string();
                m.name = name.to_string();
                m
            })
            .unwrap_or_else(|| FileMeta::file(join_path(parent_id, name), name, parent_id, size));
        self.cache
            .lock()
            .expect("115 cache poisoned")
            .remove(parent_id);
        Ok(meta)
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        self.ensure_writable().await?;
        let (fid, _) = self.resolve(file_id).await?;
        self.api_post_form("/open/ufile/delete", vec![("fid".into(), fid)])
            .await?;
        self.cache
            .lock()
            .expect("115 cache poisoned")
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
        let (fid, mut meta) = self.resolve(file_id).await?;
        let (pid, _) = self.resolve(target_parent_id).await?;
        self.api_post_form(
            "/open/ufile/move",
            vec![("fid".into(), fid.clone()), ("pid".into(), pid)],
        )
        .await?;
        let name = new_name
            .map(ToString::to_string)
            .unwrap_or_else(|| meta.name.clone());
        if let Some(new_name) = new_name {
            self.api_post_form(
                "/open/ufile/update",
                vec![
                    ("fid".into(), fid),
                    ("file_name".into(), new_name.to_string()),
                ],
            )
            .await?;
            meta.name = new_name.to_string();
        }
        self.cache
            .lock()
            .expect("115 cache poisoned")
            .remove(&parent_path(file_id));
        self.cache
            .lock()
            .expect("115 cache poisoned")
            .remove(target_parent_id);
        meta.file_id = join_path(target_parent_id, &name);
        meta.parent_id = target_parent_id.to_string();
        Ok(meta)
    }

    async fn quota(&self) -> StorageResult<Quota> {
        let payload = self.api_get("/open/ufile/quota", &[]).await?;
        let total = payload
            .get("total")
            .or_else(|| payload.get("data").and_then(|d| d.get("total")))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let used = payload
            .get("used")
            .or_else(|| payload.get("data").and_then(|d| d.get("used")))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if total == 0 {
            Err(StorageError::Unsupported("115 未返回容量信息".into()))
        } else {
            Ok(Quota { total, used })
        }
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        Box::new(Self {
            id: self.id.clone(),
            http: self.http.clone(),
            access_token: Mutex::new(
                self.access_token
                    .lock()
                    .expect("115 token poisoned")
                    .clone(),
            ),
            refresh_token: Mutex::new(
                self.refresh_token
                    .lock()
                    .expect("115 token poisoned")
                    .clone(),
            ),
            read_only: self.read_only,
            root_cid: self.root_cid.clone(),
            cache: Mutex::new(HashMap::new()),
        })
    }
}

impl Pan115Provider {
    async fn pick_code(&self, file_id: &str) -> StorageResult<Option<String>> {
        let parent = parent_path(file_id);
        let name = last_segment(file_id);
        let (cid, _) = self.resolve(&parent).await?;
        let payload = self
            .api_get(
                "/open/ufile/files",
                &[
                    ("cid", cid),
                    ("limit", "500".into()),
                    ("show_dir", "1".into()),
                ],
            )
            .await?;
        let items = payload
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for item in items {
            if item.get("n").and_then(|v| v.as_str()) == Some(name.as_str()) {
                return Ok(item
                    .get("pc")
                    .or_else(|| item.get("pick_code"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string));
            }
        }
        Ok(None)
    }
}

fn parse_item(item: &Value) -> Option<FileMeta> {
    let name = item
        .get("n")
        .or_else(|| item.get("name"))
        .or_else(|| item.get("file_name"))
        .and_then(|v| v.as_str())?
        .to_string();
    let fid = item
        .get("fid")
        .or_else(|| item.get("file_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let cid = item.get("cid").and_then(|v| v.as_str()).unwrap_or("");
    let ico = item.get("ico").and_then(|v| v.as_str()).unwrap_or("");
    let is_dir = ico == "folder" || (!fid.is_empty() && cid == fid);
    let size = item
        .get("s")
        .or_else(|| item.get("size"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            item.get("s")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let modified = item
        .get("t")
        .or_else(|| item.get("mtime"))
        .and_then(|v| v.as_i64())
        .or_else(|| {
            item.get("t")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<i64>().ok())
        })
        .and_then(|secs| {
            if secs > 0 {
                Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
            } else {
                None
            }
        })
        .unwrap_or_else(SystemTime::now);
    let mut meta = if is_dir {
        FileMeta::directory(fid, name, "")
    } else {
        FileMeta::file(fid, name, "", size)
    };
    meta.modified_at = modified;
    meta.content_hash = item
        .get("sha")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    Some(meta)
}

fn extract_download_url(payload: &Value) -> Option<String> {
    if let Some(url) = payload.get("url").and_then(|v| v.as_str()) {
        return Some(url.to_string());
    }
    let data = payload.get("data")?;
    if let Some(url) = data.get("url").and_then(|v| v.as_str()) {
        return Some(url.to_string());
    }
    if let Some(url) = data
        .get("url")
        .and_then(|v| v.get("url"))
        .and_then(|v| v.as_str())
    {
        return Some(url.to_string());
    }
    data.as_array()
        .and_then(|list| list.first())
        .and_then(|first| first.get("url"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

fn parent_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
    }
}

fn last_segment(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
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
        quota: false,
        sha1: true,
        md5: false,
    }
}
