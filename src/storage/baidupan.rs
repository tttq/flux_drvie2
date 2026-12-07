//! 百度网盘开放平台适配。
//!
//! 使用 OAuth2 Refresh Token 续期，文件 ID 映射为绝对路径；下载走 dlink + Range，
//! 上传走 precreate / superfile2 / create 三段式流程，并支持 MD5 秒传结果解析。

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::storage::traits::{
    FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult,
};
use crate::utils::error::StorageError;
use crate::utils::hash::{self, StreamHasher};
use crate::utils::http_client::HttpClient;

const PAN_API: &str = "https://pan.baidu.com/rest/2.0/xpan";
const OAUTH_API: &str = "https://openapi.baidu.com/oauth/2.0/token";
const BLOCK: usize = 4 * 1024 * 1024;

#[derive(Debug, serde::Deserialize)]
struct BaiduOptions {
    #[serde(default, alias = "client_id")]
    app_key: String,
    #[serde(default, alias = "client_secret")]
    secret_key: String,
    #[serde(default)]
    auth_mode: Option<String>,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    root: Option<String>,
    #[serde(default)]
    read_only: bool,
}

struct TokenState {
    access_token: String,
    refresh_token: String,
    expires_at: Instant,
}

pub struct BaiduPanProvider {
    id: String,
    app_key: String,
    secret_key: String,
    read_only: bool,
    root: String,
    http: HttpClient,
    token: Mutex<TokenState>,
    cache: Mutex<HashMap<String, (Vec<FileMeta>, Instant)>>,
    fsid_cache: Mutex<HashMap<String, u64>>,
}

impl BaiduPanProvider {
    pub fn new(
        id: impl Into<String>,
        options: &serde_json::Value,
        http: HttpClient,
    ) -> StorageResult<Self> {
        let opts: BaiduOptions = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("百度网盘配置无效: {err}")))?;
        if opts.refresh_token.is_empty() && opts.access_token.is_empty() {
            return Err(StorageError::Config(
                "百度网盘需要 refresh_token 或 access_token".into(),
            ));
        }
        let (app_key, secret_key) = if opts.auth_mode.as_deref() == Some("device")
            || (opts.app_key.trim().is_empty() && opts.secret_key.trim().is_empty())
        {
            // 网页设备码授权模式：使用公开的客户端身份，用户无需填写开放平台应用参数。
            (
                crate::storage::builtin_apps::baidu_device_app_key(),
                crate::storage::builtin_apps::baidu_device_secret_key(),
            )
        } else if opts.app_key.trim().is_empty() || opts.secret_key.trim().is_empty() {
            return Err(StorageError::Config(
                "百度网盘 app_key 与 secret_key 必须同时填写，或全部留空使用内置授权".into(),
            ));
        } else {
            (opts.app_key, opts.secret_key)
        };
        let expires = if opts.access_token.is_empty() {
            Instant::now()
        } else {
            Instant::now() + Duration::from_secs(opts.expires_in.unwrap_or(3600).max(300))
        };
        Ok(Self {
            id: id.into(),
            app_key,
            secret_key,
            read_only: opts.read_only,
            root: opts.root.unwrap_or_else(|| "/".into()),
            http,
            token: Mutex::new(TokenState {
                access_token: opts.access_token,
                refresh_token: opts.refresh_token,
                expires_at: expires,
            }),
            cache: Mutex::new(HashMap::new()),
            fsid_cache: Mutex::new(HashMap::new()),
        })
    }

    async fn token(&self) -> StorageResult<String> {
        {
            let state = self.token.lock().expect("baidu token poisoned");
            if !state.access_token.is_empty() && state.expires_at > Instant::now() {
                return Ok(state.access_token.clone());
            }
        }
        self.refresh().await
    }

    async fn refresh(&self) -> StorageResult<String> {
        let refresh_token = self
            .token
            .lock()
            .expect("baidu token poisoned")
            .refresh_token
            .clone();
        if refresh_token.is_empty() || self.app_key.is_empty() {
            // 没有 refresh_token 时只能继续使用现有 access_token。
            let state = self.token.lock().expect("baidu token poisoned");
            if !state.access_token.is_empty() {
                return Ok(state.access_token.clone());
            }
            return Err(StorageError::Auth("百度网盘授权已失效".into()));
        }
        let resp = self
            .http
            .send(|| {
                self.http.raw().post(OAUTH_API).form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token.as_str()),
                    ("client_id", self.app_key.as_str()),
                    ("client_secret", self.secret_key.as_str()),
                ])
            })
            .await?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            return Err(StorageError::Auth(format!(
                "百度网盘刷新令牌失败（HTTP {status}）: {text}"
            )));
        }
        let payload: Value = resp.json().await.map_err(StorageError::from)?;
        let access = payload
            .get("access_token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| StorageError::Auth("百度网盘未返回 access_token".into()))?
            .to_string();
        let expires = payload
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .unwrap_or(2592000)
            .saturating_sub(120);
        let mut state = self.token.lock().expect("baidu token poisoned");
        state.access_token = access.clone();
        if let Some(new_refresh) = payload.get("refresh_token").and_then(|v| v.as_str()) {
            state.refresh_token = new_refresh.to_string();
        }
        state.expires_at = Instant::now() + Duration::from_secs(expires.max(60));
        Ok(access)
    }

    async fn api_json(&self, method: &str, params: Vec<(String, String)>) -> StorageResult<Value> {
        let token = self.token().await?;
        let url = format!("{}/file", PAN_API);
        let mut params = params;
        params.push(("method".into(), method.to_string()));
        params.push(("access_token".into(), token.clone()));
        let resp = self
            .http
            .send(|| {
                let builder = self.http.raw().get(&url).query(&params);
                builder
            })
            .await?;
        self.check_response(resp).await
    }

    async fn api_form(&self, method: &str, form: Vec<(String, String)>) -> StorageResult<Value> {
        let token = self.token().await?;
        let url = format!("{}/file", PAN_API);
        let mut form = form;
        form.push(("method".into(), method.to_string()));
        form.push(("access_token".into(), token));
        let resp = self
            .http
            .send(|| {
                let builder = self.http.raw().post(&url).form(&form);
                builder
            })
            .await?;
        self.check_response(resp).await
    }

    async fn check_response(&self, resp: reqwest::Response) -> StorageResult<Value> {
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            let mut state = self.token.lock().expect("baidu token poisoned");
            state.access_token.clear();
            state.expires_at = Instant::now();
            return Err(StorageError::Auth(format!(
                "百度网盘授权失效（HTTP {status}）"
            )));
        }
        let resp = HttpClient::ensure_success(resp).await?;
        let payload: Value = resp.json().await.map_err(StorageError::from)?;
        let errno = payload.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
        if errno != 0 {
            let msg = payload
                .get("errmsg")
                .or_else(|| payload.get("request_id"))
                .map(|v| v.to_string())
                .unwrap_or_else(|| format!("errno={errno}"));
            if matches!(errno, -6 | 111) {
                let mut state = self.token.lock().expect("baidu token poisoned");
                state.access_token.clear();
                state.expires_at = Instant::now();
            }
            return Err(match errno {
                -6 | 111 => StorageError::Auth(format!("百度网盘授权失效: {msg}")),
                -8 | 12 => StorageError::AlreadyExists(format!("同名文件已存在: {msg}")),
                -9 | 2 => StorageError::NotFound(format!("文件不存在: {msg}")),
                -10 => StorageError::PermissionDenied(format!("无权限: {msg}")),
                31066 | 31363 => StorageError::RateLimited {
                    message: msg,
                    retry_after: None,
                },
                _ => StorageError::Api {
                    status,
                    code: Some(errno.to_string()),
                    message: msg,
                },
            });
        }
        Ok(payload)
    }

    async fn list_raw(&self, dir: &str) -> StorageResult<Vec<FileMeta>> {
        {
            let cache = self.cache.lock().expect("baidu cache poisoned");
            if let Some((items, at)) = cache.get(dir) {
                if at.elapsed() < Duration::from_secs(3) {
                    return Ok(items.clone());
                }
            }
        }
        let mut start = 0u32;
        let limit = 1000u32;
        let mut items = Vec::new();
        loop {
            let payload = self
                .api_json(
                    "list",
                    vec![
                        ("dir".into(), dir.to_string()),
                        ("start".into(), start.to_string()),
                        ("limit".into(), limit.to_string()),
                        ("order".into(), "name".into()),
                        ("web".into(), "1".into()),
                    ],
                )
                .await?;
            let list = payload
                .get("list")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            for item in &list {
                if let Some(meta) = self.item_to_meta(item, dir) {
                    if !meta.is_dir {
                        self.fsid_cache.lock().expect("baidu fsid poisoned").insert(
                            meta.file_id.clone(),
                            item.get("fs_id").and_then(|v| v.as_u64()).unwrap_or(0),
                        );
                    }
                    items.push(meta);
                }
            }
            start += list.len() as u32;
            if list.is_empty() || list.len() < limit as usize {
                break;
            }
        }
        items.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        });
        self.cache
            .lock()
            .expect("baidu cache poisoned")
            .insert(dir.to_string(), (items.clone(), Instant::now()));
        Ok(items)
    }

    fn item_to_meta(&self, item: &Value, parent: &str) -> Option<FileMeta> {
        let name = item
            .get("server_filename")
            .and_then(|v| v.as_str())?
            .to_string();
        let path = item
            .get("path")
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if parent == "/" {
                    format!("/{name}")
                } else {
                    format!("{parent}/{name}")
                }
            });
        let is_dir = item.get("isdir").and_then(|v| v.as_i64()).unwrap_or(0) == 1;
        let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let modified = item
            .get("server_mtime")
            .and_then(|v| v.as_i64())
            .and_then(|secs| {
                if secs > 0 {
                    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
                } else {
                    None
                }
            })
            .unwrap_or_else(SystemTime::now);
        let mut meta = if is_dir {
            FileMeta::directory(path, name, parent)
        } else {
            FileMeta::file(path, name, parent, size)
        };
        meta.modified_at = modified;
        meta.content_hash = item
            .get("md5")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        Some(meta)
    }

    async fn resolve(&self, path: &str) -> StorageResult<FileMeta> {
        if path == "/" || path.is_empty() {
            return Ok(FileMeta::directory("/", "/", "/"));
        }
        let parent = parent_path(path);
        let name = last_segment(path);
        let items = self.list_raw(&parent).await?;
        items
            .into_iter()
            .find(|item| item.name == name)
            .ok_or_else(|| StorageError::NotFound(format!("路径不存在: {path}")))
    }

    async fn fs_id_of(&self, path: &str) -> StorageResult<u64> {
        if let Some(id) = self
            .fsid_cache
            .lock()
            .expect("baidu fsid poisoned")
            .get(path)
            .copied()
        {
            if id != 0 {
                return Ok(id);
            }
        }
        // 通过父目录列表刷新 fs_id 缓存。
        let parent = parent_path(path);
        let _ = self.list_raw(&parent).await?;
        self.fsid_cache
            .lock()
            .expect("baidu fsid poisoned")
            .get(path)
            .copied()
            .filter(|id| *id != 0)
            .ok_or_else(|| StorageError::Other(format!("无法解析百度网盘 fs_id: {path}")))
    }

    async fn ensure_writable(&self) -> StorageResult<()> {
        if self.read_only {
            Err(StorageError::PermissionDenied("该百度网盘为只读".into()))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl StorageProvider for BaiduPanProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "baidupan"
    }

    fn root_id(&self) -> String {
        self.root.clone()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        caps_preview()
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        // access_token 可能是长期令牌（或未配置 refresh_token），先验证再决定是否刷新。
        let has_access = {
            let state = self.token.lock().expect("baidu token poisoned");
            !state.access_token.is_empty()
        };
        if has_access {
            match self.list_raw(&self.root).await {
                Ok(_) => return Ok(()),
                Err(StorageError::Auth(_)) => {}
                Err(err) => return Err(err),
            }
        }
        {
            let mut state = self.token.lock().expect("baidu token poisoned");
            state.expires_at = Instant::now();
            state.access_token.clear();
        }
        self.token().await?;
        self.list_raw(&self.root).await?;
        Ok(())
    }

    async fn credential_expiry_secs(&self) -> Option<u64> {
        let state = self.token.lock().expect("baidu token poisoned");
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

    async fn export_credentials(&self) -> Option<serde_json::Value> {
        let state = self.token.lock().expect("baidu token poisoned");
        if state.refresh_token.is_empty() {
            None
        } else {
            Some(serde_json::json!({
                "refresh_token": state.refresh_token,
                "access_token": state.access_token,
                "expires_in": state.expires_at.saturating_duration_since(Instant::now()).as_secs(),
            }))
        }
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        self.list_raw(dir_id).await
    }

    async fn get_meta(&self, file_id: &str) -> StorageResult<FileMeta> {
        self.resolve(file_id).await
    }

    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let fs_id = self.fs_id_of(file_id).await?;
        let token = self.token().await?;
        let url = format!("{}/multimedia", PAN_API);
        let resp = self
            .http
            .send(|| {
                self.http.raw().get(&url).query(&[
                    ("method", "filemetas".to_string()),
                    ("access_token", token.clone()),
                    ("fsids", format!("[{fs_id}]")),
                    ("dlink", "1".to_string()),
                ])
            })
            .await?;
        let payload = self.check_response(resp).await?;
        let dlink = payload
            .get("info")
            .and_then(|v| v.as_array())
            .and_then(|list| list.first())
            .and_then(|info| info.get("dlink"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| StorageError::Other("百度网盘未返回下载链接".into()))?;
        let separator = if dlink.contains('?') { '&' } else { '?' };
        let url = format!("{dlink}{separator}access_token={token}");
        let end = offset.saturating_add(length).saturating_sub(1);
        let resp = self
            .http
            .send(|| {
                self.http
                    .raw()
                    .get(&url)
                    .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"))
                    .header(reqwest::header::USER_AGENT, "pan.baidu.com")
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
        let path = join_path(parent_id, name);
        self.api_form(
            "create",
            vec![
                ("path".into(), path.clone()),
                ("isdir".into(), "1".into()),
                ("size".into(), "0".into()),
                ("rtype".into(), "1".into()),
            ],
        )
        .await?;
        self.cache
            .lock()
            .expect("baidu cache poisoned")
            .remove(parent_id);
        Ok(FileMeta::directory(path, name, parent_id))
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        _size: u64,
        mut data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        self.ensure_writable().await?;
        let path = join_path(parent_id, name);
        let temp = std::env::temp_dir().join(format!("fluxbaidu-{}", uuid::Uuid::new_v4()));
        let mut file = tokio::fs::File::create(&temp).await?;
        let mut hasher = StreamHasher::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let copy_result: std::io::Result<()> = async {
            loop {
                let n = data.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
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
        let hashes = hasher.finish();
        let block_list = match compute_blocks(&temp).await {
            Ok(list) => list,
            Err(err) => {
                let _ = tokio::fs::remove_file(&temp).await;
                return Err(err);
            }
        };
        let block_json = serde_json::to_string(&block_list).map_err(StorageError::from)?;
        let precreate = self
            .api_form(
                "precreate",
                vec![
                    ("path".into(), path.clone()),
                    ("size".into(), hashes.size.to_string()),
                    ("isdir".into(), "0".into()),
                    ("autoinit".into(), "1".into()),
                    ("rtype".into(), "3".into()),
                    ("block_list".into(), block_json.clone()),
                ],
            )
            .await?;
        let return_type = precreate
            .get("return_type")
            .and_then(|v| v.as_i64())
            .unwrap_or(1);
        if return_type == 2 {
            let _ = tokio::fs::remove_file(&temp).await;
            self.cache
                .lock()
                .expect("baidu cache poisoned")
                .remove(parent_id);
            let mut meta = FileMeta::file(path, name, parent_id, hashes.size);
            meta.content_hash = Some(hashes.md5);
            return Ok(meta);
        }
        let upload_id = precreate
            .get("uploadid")
            .and_then(|v| v.as_str())
            .ok_or_else(|| StorageError::Other("百度网盘预上传未返回 uploadid".into()))?
            .to_string();
        let token = self.token().await?;
        let url = format!("{}/file", PAN_API);
        for (index, _) in block_list.iter().enumerate() {
            let offset = (index * BLOCK) as u64;
            let want = ((hashes.size - offset) as usize).min(BLOCK);
            let mut block = tokio::fs::File::open(&temp).await?;
            use tokio::io::AsyncSeekExt;
            block.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut bytes = vec![0u8; want];
            block.read_exact(&mut bytes).await?;
            drop(block);
            let part = reqwest::multipart::Part::bytes(bytes).file_name("file".to_string());
            let form = reqwest::multipart::Form::new()
                .text("method", "superfile2")
                .text("access_token", token.clone())
                .text("uploadid", upload_id.clone())
                .text("path", path.clone())
                .text("partseq", index.to_string())
                .part("file", part);
            let resp = self
                .http
                .raw()
                .post(&url)
                .multipart(form)
                .send()
                .await
                .map_err(StorageError::from)?;
            let payload = self.check_response(resp).await?;
            let _ = payload;
        }
        let block_json = serde_json::to_string(&block_list).map_err(StorageError::from)?;
        self.api_form(
            "create",
            vec![
                ("path".into(), path.clone()),
                ("size".into(), hashes.size.to_string()),
                ("isdir".into(), "0".into()),
                ("uploadid".into(), upload_id),
                ("block_list".into(), block_json),
                ("rtype".into(), "3".into()),
            ],
        )
        .await?;
        let _ = tokio::fs::remove_file(&temp).await;
        self.cache
            .lock()
            .expect("baidu cache poisoned")
            .remove(parent_id);
        let mut meta = FileMeta::file(path, name, parent_id, hashes.size);
        meta.content_hash = Some(hashes.md5);
        Ok(meta)
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        self.ensure_writable().await?;
        self.api_form(
            "filemanager",
            vec![
                ("opera".into(), "delete".into()),
                ("async".into(), "0".into()),
                ("filelist".into(), serde_json::to_string(&[file_id])?),
            ],
        )
        .await?;
        self.cache
            .lock()
            .expect("baidu cache poisoned")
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
        let source_parent = parent_path(file_id);
        if target_parent_id != source_parent {
            self.api_form(
                "filemanager",
                vec![
                    ("opera".into(), "move".into()),
                    ("filelist".into(), serde_json::to_string(&[file_id])?),
                    ("dest".into(), target_parent_id.to_string()),
                ],
            )
            .await?;
        }
        let mut target = join_path(target_parent_id, new_name.unwrap_or(&last_segment(file_id)));
        if new_name.is_some() {
            self.api_form(
                "filemanager",
                vec![
                    ("opera".into(), "rename".into()),
                    ("filelist".into(), serde_json::to_string(&[file_id])?),
                    ("newname".into(), new_name.unwrap_or_default().to_string()),
                ],
            )
            .await?;
            target = join_path(target_parent_id, new_name.unwrap_or_default());
        }
        self.cache
            .lock()
            .expect("baidu cache poisoned")
            .remove(&source_parent);
        self.cache
            .lock()
            .expect("baidu cache poisoned")
            .remove(target_parent_id);
        match self.resolve(&target).await {
            Ok(meta) => Ok(meta),
            Err(_) => Ok(FileMeta::file(
                target.clone(),
                last_segment(&target),
                target_parent_id,
                0,
            )),
        }
    }

    async fn quota(&self) -> StorageResult<Quota> {
        let token = self.token().await?;
        let resp = self
            .http
            .send(|| {
                self.http
                    .raw()
                    .get("https://pan.baidu.com/api/quota")
                    .query(&[
                        ("access_token", token.clone()),
                        ("checkfree", "1".to_string()),
                        ("checkexpire", "1".to_string()),
                    ])
            })
            .await?;
        let resp = HttpClient::ensure_success(resp).await?;
        let payload: Value = resp.json().await.map_err(StorageError::from)?;
        let total = payload.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
        let used = payload.get("used").and_then(|v| v.as_u64()).unwrap_or(0);
        Ok(Quota { total, used })
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        let state = self.token.lock().expect("baidu token poisoned");
        Box::new(Self {
            id: self.id.clone(),
            app_key: self.app_key.clone(),
            secret_key: self.secret_key.clone(),
            read_only: self.read_only,
            root: self.root.clone(),
            http: self.http.clone(),
            token: Mutex::new(TokenState {
                access_token: state.access_token.clone(),
                refresh_token: state.refresh_token.clone(),
                expires_at: state.expires_at,
            }),
            cache: Mutex::new(HashMap::new()),
            fsid_cache: Mutex::new(HashMap::new()),
        })
    }
}

async fn compute_blocks(path: &std::path::Path) -> StorageResult<Vec<String>> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut blocks = Vec::new();
    let mut buf = vec![0u8; BLOCK];
    loop {
        let mut filled = 0usize;
        while filled < BLOCK {
            let n = file.read(&mut buf[filled..]).await?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        blocks.push(hash::md5_hex(&buf[..filled]));
        if filled < BLOCK {
            break;
        }
    }
    if blocks.is_empty() {
        blocks.push(hash::md5_hex(b""));
    }
    Ok(blocks)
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
        rapid_upload: true,
        server_side_copy: false,
        can_move: true,
        quota: true,
        sha1: false,
        md5: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PerformanceConfig;

    #[test]
    fn empty_app_credentials_use_builtin_device_identity() {
        let http = HttpClient::new(&PerformanceConfig::default(), 0).expect("http client");
        let provider = BaiduPanProvider::new(
            "test",
            &serde_json::json!({"refresh_token": "device-refresh-token"}),
            http,
        )
        .expect("device mode provider");
        assert_eq!(
            provider.app_key,
            crate::storage::builtin_apps::baidu_device_app_key()
        );
        assert!(!provider.secret_key.is_empty());
    }
}
