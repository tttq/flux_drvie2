//! WebDAV 客户端存储适配器：把任意标准 WebDAV 服务纳入统一 VFS。
//!
//! 支持 PROPFIND 列目录、Range 读取、流式 PUT、MKCOL、MOVE、COPY、DELETE 与配额查询。

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::Deserialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncRead;

use crate::storage::traits::{
    FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult,
};
use crate::utils::error::StorageError;
use crate::utils::http_client::HttpClient;

#[derive(Debug, Deserialize)]
struct WebDavOptions {
    #[serde(alias = "base_url", alias = "url", alias = "endpoint")]
    url: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    #[allow(dead_code)]
    timeout_secs: Option<u64>,
}

pub struct WebDavClientProvider {
    id: String,
    base: String,
    base_path: String,
    username: String,
    password: String,
    read_only: bool,
    http: HttpClient,
}

impl WebDavClientProvider {
    pub fn new(
        id: impl Into<String>,
        options: &serde_json::Value,
        http: HttpClient,
    ) -> StorageResult<Self> {
        let opts: WebDavOptions = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("WebDAV 配置无效: {err}")))?;
        let mut url = url::Url::parse(opts.url.trim())
            .map_err(|err| StorageError::Config(format!("WebDAV 地址无效: {err}")))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(StorageError::Config("WebDAV 地址必须是 http(s)".into()));
        }
        let base_path = {
            let decoded = percent_decode_str(url.path())
                .decode_utf8_lossy()
                .to_string();
            let path = decoded.trim_end_matches('/').to_string();
            if path.is_empty() {
                "/".to_string()
            } else {
                path
            }
        };
        url.set_query(None);
        url.set_fragment(None);
        let mut base = url.to_string();
        if !base.ends_with('/') {
            base.push('/');
        }
        Ok(Self {
            id: id.into(),
            base,
            base_path,
            username: opts.username,
            password: opts.password,
            read_only: opts.read_only,
            http,
        })
    }

    fn url_for(&self, file_id: &str) -> String {
        const SEGMENT: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
            .remove(b'.')
            .remove(b'-')
            .remove(b'_')
            .remove(b'~');
        let trimmed = file_id.trim_start_matches('/');
        if trimmed.is_empty() {
            return self.base.clone();
        }
        let encoded = trimmed
            .split('/')
            .map(|seg| utf8_percent_encode(seg, SEGMENT).to_string())
            .collect::<Vec<_>>()
            .join("/");
        format!("{}{}", self.base, encoded)
    }

    fn auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.username.is_empty() {
            builder
        } else {
            builder.basic_auth(&self.username, Some(&self.password))
        }
    }

    fn path_from_href(&self, href: &str) -> Option<String> {
        let href = href.trim();
        let url = if href.starts_with("http://") || href.starts_with("https://") {
            url::Url::parse(href).ok()?
        } else {
            url::Url::parse(&format!("http://placeholder{}", ensure_leading_slash(href))).ok()?
        };
        let path = percent_decode_str(url.path())
            .decode_utf8_lossy()
            .to_string();
        let path = path.trim_end_matches('/');
        let base = self.base_path.trim_end_matches('/');
        let relative = if path == base {
            ""
        } else if let Some(rest) = path.strip_prefix(&format!("{base}/")) {
            rest
        } else if base.is_empty() {
            path.trim_start_matches('/')
        } else {
            return None;
        };
        Some(if relative.is_empty() {
            "/".to_string()
        } else {
            format!("/{relative}")
        })
    }

    async fn propfind(&self, file_id: &str, depth: &str) -> StorageResult<String> {
        let url = self.url_for(file_id);
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:allprop/></d:propfind>"#;
        let resp = self
            .http
            .send(|| {
                let builder = self
                    .http
                    .raw()
                    .request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), &url)
                    .header("Depth", depth)
                    .header("Accept-Encoding", "identity")
                    .header("Content-Type", "application/xml; charset=utf-8")
                    .body(body);
                self.auth(builder)
            })
            .await?;
        let resp = HttpClient::ensure_success(resp).await?;
        resp.text().await.map_err(StorageError::from)
    }
}

#[async_trait]
impl StorageProvider for WebDavClientProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "webdav"
    }

    fn root_id(&self) -> String {
        "/".into()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            read: true,
            write: !self.read_only,
            range_read: true,
            rapid_upload: false,
            server_side_copy: !self.read_only,
            can_move: !self.read_only,
            quota: true,
            sha1: false,
            md5: false,
        }
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        self.propfind("/", "0").await.map(|_| ())
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        let xml = self.propfind(dir_id, "1").await?;
        let mut entries = parse_propfind(&xml, self)?;
        entries.retain(|entry| entry.file_id != dir_id);
        for entry in &mut entries {
            entry.parent_id = dir_id.to_string();
        }
        entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        });
        if entries.is_empty() && dir_id == "/" {
            // 某些服务端在根目录 PROPFIND 只返回自身；再确认一次根是否可访问。
            let _ = self.get_meta("/").await?;
        }
        Ok(entries)
    }

    async fn get_meta(&self, file_id: &str) -> StorageResult<FileMeta> {
        let xml = self.propfind(file_id, "0").await?;
        parse_propfind(&xml, self)?
            .into_iter()
            .find(|entry| entry.file_id == file_id)
            .ok_or_else(|| StorageError::NotFound(file_id.to_string()))
    }

    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let url = self.url_for(file_id);
        let end = offset.saturating_add(length).saturating_sub(1);
        let resp = self
            .http
            .send(|| {
                let builder = self
                    .http
                    .raw()
                    .get(&url)
                    .header("Accept-Encoding", "identity")
                    .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"));
                self.auth(builder)
            })
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(Bytes::new());
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(StorageError::NotFound(file_id.to_string()));
        }
        let resp = HttpClient::ensure_success(resp).await?;
        let data = resp.bytes().await.map_err(StorageError::from)?;
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            return Ok(data);
        }
        // 服务端忽略 Range：手工切片。
        let start = offset as usize;
        if start >= data.len() {
            return Ok(Bytes::new());
        }
        let end = (start + length as usize).min(data.len());
        Ok(data.slice(start..end))
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied(
                "该 WebDAV 存储为只读".into(),
            ));
        }
        let target = join_id(parent_id, name);
        let url = self.url_for(&target);
        let resp = self
            .http
            .send(|| {
                self.auth(
                    self.http
                        .raw()
                        .request(reqwest::Method::from_bytes(b"MKCOL").unwrap(), &url),
                )
            })
            .await?;
        match resp.status().as_u16() {
            201 | 200 => self.get_meta(&target).await,
            405 => Err(StorageError::AlreadyExists(format!("目录已存在: {name}"))),
            _ => {
                let resp = HttpClient::ensure_success(resp).await?;
                let _ = resp;
                self.get_meta(&target).await
            }
        }
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied(
                "该 WebDAV 存储为只读".into(),
            ));
        }
        let target = join_id(parent_id, name);
        let url = self.url_for(&target);
        let stream = tokio_util::io::ReaderStream::new(data);
        let body = reqwest::Body::wrap_stream(stream);
        let builder = self
            .http
            .raw()
            .put(&url)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(body);
        let resp = self.http.send_once(self.auth(builder)).await?;
        match resp.status().as_u16() {
            200 | 201 | 204 => self.get_meta(&target).await,
            _ => {
                let err = HttpClient::ensure_success(resp).await.err();
                Err(err.unwrap_or_else(|| StorageError::Other("WebDAV 上传失败".into())))
            }
        }
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        if self.read_only {
            return Err(StorageError::PermissionDenied(
                "该 WebDAV 存储为只读".into(),
            ));
        }
        if file_id == "/" {
            return Err(StorageError::PermissionDenied(
                "不能删除 WebDAV 根目录".into(),
            ));
        }
        let url = self.url_for(file_id);
        let resp = self
            .http
            .send(|| self.auth(self.http.raw().delete(&url)))
            .await?;
        match resp.status().as_u16() {
            200 | 204 | 404 => Ok(()),
            _ => {
                HttpClient::ensure_success(resp).await?;
                Ok(())
            }
        }
    }

    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied(
                "该 WebDAV 存储为只读".into(),
            ));
        }
        let name = new_name
            .map(ToString::to_string)
            .unwrap_or_else(|| last_segment(file_id));
        let target = join_id(target_parent_id, &name);
        if target == file_id {
            return self.get_meta(file_id).await;
        }
        let src = self.url_for(file_id);
        let dest = self.url_for(&target);
        let resp = self
            .http
            .send(|| {
                let builder = self
                    .http
                    .raw()
                    .request(reqwest::Method::from_bytes(b"MOVE").unwrap(), &src)
                    .header("Destination", dest.clone())
                    .header("Overwrite", "T");
                self.auth(builder)
            })
            .await?;
        match resp.status().as_u16() {
            200 | 201 | 204 => self.get_meta(&target).await,
            _ => {
                HttpClient::ensure_success(resp).await?;
                self.get_meta(&target).await
            }
        }
    }

    async fn copy_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied(
                "该 WebDAV 存储为只读".into(),
            ));
        }
        let name = new_name
            .map(ToString::to_string)
            .unwrap_or_else(|| last_segment(file_id));
        let target = join_id(target_parent_id, &name);
        let src = self.url_for(file_id);
        let dest = self.url_for(&target);
        let resp = self
            .http
            .send(|| {
                let builder = self
                    .http
                    .raw()
                    .request(reqwest::Method::from_bytes(b"COPY").unwrap(), &src)
                    .header("Destination", dest.clone())
                    .header("Depth", "infinity")
                    .header("Overwrite", "T");
                self.auth(builder)
            })
            .await?;
        match resp.status().as_u16() {
            200 | 201 | 204 => self.get_meta(&target).await,
            _ => {
                HttpClient::ensure_success(resp).await?;
                self.get_meta(&target).await
            }
        }
    }

    async fn quota(&self) -> StorageResult<Quota> {
        let url = self.url_for("/");
        let body = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop>
<d:quota-used-bytes/><d:quota-available-bytes/>
</d:prop></d:propfind>"#;
        let resp = self
            .http
            .send(|| {
                let builder = self
                    .http
                    .raw()
                    .request(reqwest::Method::from_bytes(b"PROPFIND").unwrap(), &url)
                    .header("Depth", "0")
                    .header("Content-Type", "application/xml; charset=utf-8")
                    .body(body);
                self.auth(builder)
            })
            .await?;
        let resp = HttpClient::ensure_success(resp).await?;
        let xml = resp.text().await.map_err(StorageError::from)?;
        let (used, available) = parse_quota(&xml);
        if used == 0 && available == 0 {
            return Err(StorageError::Unsupported("服务端未提供配额信息".into()));
        }
        Ok(Quota {
            total: used.saturating_add(available),
            used,
        })
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        Box::new(Self {
            id: self.id.clone(),
            base: self.base.clone(),
            base_path: self.base_path.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            read_only: self.read_only,
            http: self.http.clone(),
        })
    }
}

fn ensure_leading_slash(value: &str) -> String {
    if value.starts_with('/') {
        value.to_string()
    } else {
        format!("/{value}")
    }
}

fn join_id(parent_id: &str, name: &str) -> String {
    if parent_id == "/" || parent_id.is_empty() {
        format!("/{name}")
    } else {
        format!("{}/{}", parent_id.trim_end_matches('/'), name)
    }
}

fn last_segment(file_id: &str) -> String {
    file_id
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("unnamed")
        .to_string()
}

fn parse_propfind(xml: &str, provider: &WebDavClientProvider) -> StorageResult<Vec<FileMeta>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut entries = Vec::new();
    let mut current: Option<PartialMeta> = None;
    let mut current_tag = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                let name = local.as_ref();
                match name {
                    "response" => current = Some(PartialMeta::default()),
                    "collection" => {
                        if let Some(meta) = current.as_mut() {
                            meta.is_dir = true;
                        }
                    }
                    _ => current_tag = name.to_string(),
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                if local.as_ref() == "collection" {
                    if let Some(meta) = current.as_mut() {
                        meta.is_dir = true;
                    }
                }
            }
            Ok(Event::Text(text)) => {
                let value = xml_unescape(text.as_ref());
                if let Some(meta) = current.as_mut() {
                    match current_tag.as_str() {
                        "href" => meta.href = Some(value),
                        "displayname" => meta.display_name = Some(value),
                        "getcontentlength" => meta.size = value.trim().parse::<u64>().ok(),
                        "getlastmodified" => meta.modified = parse_http_date(&value),
                        "creationdate" => meta.created = parse_iso_date(&value),
                        "getetag" => meta.etag = Some(value),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let local = e.local_name();
                if local.as_ref() == "response" {
                    if let Some(meta) = current.take() {
                        if let Some(href) = meta.href.as_deref() {
                            if let Some(file_id) = provider.path_from_href(href) {
                                let name = meta.display_name.clone().unwrap_or_else(|| {
                                    if file_id == "/" {
                                        "/".to_string()
                                    } else {
                                        last_segment(&file_id)
                                    }
                                });
                                let parent = if file_id == "/" {
                                    "/".to_string()
                                } else {
                                    let trimmed = file_id.trim_end_matches('/');
                                    match trimmed.rfind('/') {
                                        Some(0) | None => "/".to_string(),
                                        Some(idx) => trimmed[..idx].to_string(),
                                    }
                                };
                                let mut fm = if meta.is_dir {
                                    FileMeta::directory(file_id, name, parent)
                                } else {
                                    FileMeta::file(file_id, name, parent, meta.size.unwrap_or(0))
                                };
                                fm.created_at = meta.created.unwrap_or_else(SystemTime::now);
                                fm.modified_at = meta.modified.unwrap_or_else(SystemTime::now);
                                fm.content_hash = meta.etag;
                                entries.push(fm);
                            }
                        }
                    }
                }
                current_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(StorageError::Other(format!("WebDAV XML 解析失败: {err}")));
            }
            _ => {}
        }
    }
    Ok(entries)
}

#[derive(Default)]
struct PartialMeta {
    href: Option<String>,
    display_name: Option<String>,
    is_dir: bool,
    size: Option<u64>,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    etag: Option<String>,
}

fn parse_http_date(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc2822(value.trim())
        .ok()
        .map(|dt| system_from_chrono(dt.with_timezone(&Utc)))
        .or_else(|| {
            DateTime::parse_from_rfc3339(value.trim())
                .ok()
                .map(|dt| system_from_chrono(dt.with_timezone(&Utc)))
        })
}

fn parse_iso_date(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|dt| system_from_chrono(dt.with_timezone(&Utc)))
}

fn system_from_chrono(dt: DateTime<Utc>) -> SystemTime {
    let secs = dt.timestamp();
    if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs((-secs) as u64)
    }
}

fn parse_quota(xml: &str) -> (u64, u64) {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut used = 0u64;
    let mut available = 0u64;
    let mut tag = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => tag = e.local_name().as_ref().to_string(),
            Ok(Event::Text(text)) => {
                let value = xml_unescape(text.as_ref());
                match tag.as_str() {
                    "quota-used-bytes" => used = value.trim().parse::<u64>().unwrap_or(0),
                    "quota-available-bytes" => available = value.trim().parse::<u64>().unwrap_or(0),
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    (used, available)
}

fn xml_unescape(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// 前端目录展示用能力预览。
pub fn caps_preview() -> ProviderCapabilities {
    ProviderCapabilities {
        read: true,
        write: true,
        range_read: true,
        rapid_upload: false,
        server_side_copy: true,
        can_move: true,
        quota: true,
        sha1: false,
        md5: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> WebDavClientProvider {
        let http = HttpClient::new(&crate::config::PerformanceConfig::default(), 0).unwrap();
        WebDavClientProvider::new(
            "test",
            &serde_json::json!({"url": "http://127.0.0.1:19798/dav"}),
            http,
        )
        .unwrap()
    }

    #[test]
    fn builds_urls() {
        let p = provider();
        assert_eq!(p.url_for("/"), "http://127.0.0.1:19798/dav/");
        assert_eq!(
            p.url_for("/a b/c.txt"),
            "http://127.0.0.1:19798/dav/a%20b/c.txt"
        );
    }

    #[test]
    fn maps_hrefs() {
        let p = provider();
        assert_eq!(p.path_from_href("/dav/").as_deref(), Some("/"));
        assert_eq!(
            p.path_from_href("/dav/a/b.txt").as_deref(),
            Some("/a/b.txt")
        );
        assert_eq!(
            p.path_from_href("http://127.0.0.1:19798/dav/x%20y")
                .as_deref(),
            Some("/x y")
        );
        assert_eq!(p.path_from_href("/other/x"), None);
    }

    #[test]
    fn parses_propfind_with_nested_base_path() {
        let http = HttpClient::new(&crate::config::PerformanceConfig::default(), 0).unwrap();
        let p = WebDavClientProvider::new(
            "test",
            &serde_json::json!({"url": "http://127.0.0.1:19798/dav/local/e2e-round"}),
            http,
        )
        .unwrap();
        let xml = r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:">
  <D:response><D:href>/dav/local/e2e-round/</D:href><D:propstat><D:prop>
    <D:displayname>e2e-round</D:displayname><D:resourcetype><D:collection/></D:resourcetype>
  </D:prop></D:propstat></D:response>
  <D:response><D:href>/dav/local/e2e-round/copy/</D:href><D:propstat><D:prop>
    <D:displayname>copy</D:displayname><D:resourcetype><D:collection/></D:resourcetype>
  </D:prop></D:propstat></D:response>
  <D:response><D:href>/dav/local/e2e-round/raw.txt</D:href><D:propstat><D:prop>
    <D:displayname>raw.txt</D:displayname><D:getcontentlength>21</D:getcontentlength>
  </D:prop></D:propstat></D:response>
</D:multistatus>"#;
        let entries = parse_propfind(xml, &p).unwrap();
        assert_eq!(entries.len(), 3, "应解析出自身与两个子项: {entries:?}");
        assert_eq!(entries[0].file_id, "/");
        assert_eq!(entries[1].file_id, "/copy");
        assert_eq!(entries[2].file_id, "/raw.txt");
    }

    #[test]
    fn parses_propfind_xml() {
        let p = provider();
        let xml = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:">
  <d:response>
    <d:href>/dav/</d:href>
    <d:propstat><d:prop>
      <d:displayname>/</d:displayname>
      <d:resourcetype><d:collection/></d:resourcetype>
    </d:prop></d:propstat>
  </d:response>
  <d:response>
    <d:href>/dav/file.txt</d:href>
    <d:propstat><d:prop>
      <d:displayname>file.txt</d:displayname>
      <d:getcontentlength>12</d:getcontentlength>
      <d:getlastmodified>Wed, 21 Oct 2015 07:28:00 GMT</d:getlastmodified>
    </d:prop></d:propstat>
  </d:response>
</d:multistatus>"#;
        let entries = parse_propfind(xml, &p).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].file_id, "/file.txt");
        assert_eq!(entries[1].size, 12);
    }
}
