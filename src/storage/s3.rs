//! S3 / S3 兼容对象存储适配器。
//!
//! 采用路径风格（path-style）优先，兼容 MinIO、Cloudflare R2、阿里云 OSS 的 S3 兼容端点。
//! 目录使用零字节的 `key/` 标记对象表示，所有对象操作使用 AWS Signature V4；
//! 超过 16 MiB 的上传自动切换到分片上传，避免单次 PUT 的大小限制。

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use quick_xml::events::Event;
use quick_xml::Reader;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, RANGE};
use reqwest::{Method, Response, StatusCode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use url::Url;

use crate::storage::traits::{FileMeta, ProviderCapabilities, StorageProvider, StorageResult};
use crate::utils::error::StorageError;
use crate::utils::http_client::HttpClient;

const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const MULTIPART_THRESHOLD: u64 = 16 * 1024 * 1024;
const MULTIPART_PART_SIZE: usize = 8 * 1024 * 1024;
const MAX_MULTIPART_PARTS: u64 = 10_000;
const AWS_URI_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Deserialize)]
struct S3Options {
    #[serde(alias = "url", alias = "endpoint_url", alias = "base_url")]
    endpoint: String,
    #[serde(default = "default_region")]
    region: String,
    bucket: String,
    #[serde(default, alias = "access_key_id")]
    access_key: String,
    #[serde(default, alias = "secret_access_key")]
    secret_key: String,
    #[serde(default)]
    session_token: Option<String>,
    #[serde(default = "default_path_style")]
    path_style: bool,
    #[serde(default, alias = "root_prefix")]
    prefix: String,
    #[serde(default)]
    read_only: bool,
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn default_path_style() -> bool {
    true
}

pub struct S3Provider {
    id: String,
    endpoint: Url,
    region: String,
    bucket: String,
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
    path_style: bool,
    prefix: String,
    read_only: bool,
    http: HttpClient,
}

impl S3Provider {
    pub fn new(
        id: impl Into<String>,
        options: &serde_json::Value,
        http: HttpClient,
    ) -> StorageResult<Self> {
        let opts: S3Options = serde_json::from_value(options.clone())
            .map_err(|err| StorageError::Config(format!("S3 配置无效: {err}")))?;
        let mut endpoint = Url::parse(opts.endpoint.trim())
            .map_err(|err| StorageError::Config(format!("S3 Endpoint 无效: {err}")))?;
        if endpoint.scheme() != "http" && endpoint.scheme() != "https" {
            return Err(StorageError::Config("S3 Endpoint 必须是 http(s)".into()));
        }
        if opts.bucket.trim().is_empty() || opts.bucket.contains('/') {
            return Err(StorageError::Config(
                "S3 bucket 不能为空且不能包含 /".into(),
            ));
        }
        if opts.secret_key.is_empty() != opts.access_key.is_empty() {
            return Err(StorageError::Config(
                "S3 access_key 与 secret_key 必须同时配置".into(),
            ));
        }
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        Ok(Self {
            id: id.into(),
            endpoint,
            region: if opts.region.trim().is_empty() {
                default_region()
            } else {
                opts.region.trim().to_string()
            },
            bucket: opts.bucket.trim().to_string(),
            access_key: opts.access_key.trim().to_string(),
            secret_key: opts.secret_key.trim().to_string(),
            session_token: opts.session_token.filter(|value| !value.trim().is_empty()),
            path_style: opts.path_style,
            prefix: opts
                .prefix
                .trim()
                .trim_matches('/')
                .trim_end_matches('/')
                .to_string(),
            read_only: opts.read_only,
            http,
        })
    }

    fn root_prefix(&self) -> String {
        if self.prefix.is_empty() {
            String::new()
        } else {
            format!("{}/", self.prefix)
        }
    }

    fn object_key(&self, file_id: &str) -> String {
        let relative = file_id.trim_matches('/');
        let root = self.root_prefix();
        if relative.is_empty() {
            root.trim_end_matches('/').to_string()
        } else if self.prefix.is_empty() {
            relative.to_string()
        } else {
            format!("{}{}", root, relative)
        }
    }

    fn object_key_dir(&self, file_id: &str) -> String {
        if file_id.trim_matches('/').is_empty() {
            self.root_prefix()
        } else {
            format!("{}/", self.object_key(file_id))
        }
    }

    fn child_key(&self, parent_id: &str, name: &str) -> String {
        let parent = self.object_key(parent_id);
        if parent.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", parent.trim_end_matches('/'), name)
        }
    }

    fn id_for_key(&self, key: &str) -> String {
        let root = self.root_prefix();
        let relative = key.strip_prefix(&root).unwrap_or(key);
        let relative = relative.trim_matches('/');
        if relative.is_empty() {
            "/".to_string()
        } else {
            format!("/{relative}")
        }
    }

    fn name_for_key(key: &str) -> String {
        key.trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_string()
    }

    fn parent_id_for_key(&self, key: &str) -> String {
        let trimmed = key.trim_end_matches('/');
        let prefix = self.root_prefix();
        let relative = trimmed.strip_prefix(&prefix).unwrap_or(trimmed);
        match relative.rfind('/') {
            Some(0) | None => "/".to_string(),
            Some(index) => format!("/{}", &relative[..index]),
        }
    }

    fn encode_component(value: &str) -> String {
        utf8_percent_encode(value, AWS_URI_SET).to_string()
    }

    fn encode_path(key: &str) -> String {
        key.split('/')
            .map(Self::encode_component)
            .collect::<Vec<_>>()
            .join("/")
    }

    fn encode_query_pair(key: &str, value: &str) -> String {
        format!(
            "{}={}",
            Self::encode_component(key),
            Self::encode_component(value)
        )
    }

    fn query_string(pairs: &[(String, String)]) -> String {
        pairs
            .iter()
            .map(|(key, value)| Self::encode_query_pair(key, value))
            .collect::<Vec<_>>()
            .join("&")
    }

    fn object_url(&self, key: &str, query: &[(String, String)]) -> StorageResult<Url> {
        let mut url = self.endpoint.clone();
        if !self.path_style {
            let host = url
                .host_str()
                .ok_or_else(|| StorageError::Config("S3 Endpoint 缺少主机名".into()))?;
            let host = format!("{}.{}", self.bucket, host);
            url.set_host(Some(&host))
                .map_err(|_| StorageError::Config("无法设置 S3 虚拟主机名".into()))?;
        }
        let base = url.path().trim_end_matches('/').to_string();
        let path = if self.path_style {
            let bucket = Self::encode_component(&self.bucket);
            if key.is_empty() {
                format!("{base}/{bucket}")
            } else {
                format!("{base}/{bucket}/{}", Self::encode_path(key))
            }
        } else if key.is_empty() {
            if base.is_empty() {
                "/".to_string()
            } else {
                base
            }
        } else {
            format!("{base}/{}", Self::encode_path(key))
        };
        url.set_path(&path);
        if !query.is_empty() {
            url.set_query(Some(&Self::query_string(query)));
        }
        Ok(url)
    }

    fn host_header(url: &Url) -> String {
        let mut host = url.host_str().unwrap_or("").to_string();
        if host.contains(':') && !host.starts_with('[') {
            host = format!("[{host}]");
        }
        if let Some(port) = url.port() {
            host.push(':');
            host.push_str(&port.to_string());
        }
        host
    }

    fn sign_headers(
        &self,
        method: &str,
        url: &Url,
        canonical_query: &str,
        payload_hash: &str,
        extra: &[(String, String)],
    ) -> StorageResult<Vec<(String, String)>> {
        if self.access_key.is_empty() {
            return Ok(extra.to_vec());
        }
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date = now.format("%Y%m%d").to_string();
        let mut headers = vec![
            ("host".to_string(), Self::host_header(url)),
            ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(token) = &self.session_token {
            headers.push(("x-amz-security-token".to_string(), token.clone()));
        }
        headers.extend(extra.iter().cloned());
        headers.sort_by(|a, b| a.0.cmp(&b.0));

        let canonical_headers = headers
            .iter()
            .map(|(key, value)| {
                format!("{}:{}\n", key.to_ascii_lowercase(), normalize_header(value))
            })
            .collect::<String>();
        let signed_headers = headers
            .iter()
            .map(|(key, _)| key.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(";");
        let canonical_request = format!(
            "{method}\n{}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
            url.path()
        );
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical_request.as_bytes()))
        );
        let signing_key = hmac_sha256(
            &hmac_sha256(
                &hmac_sha256(
                    &hmac_sha256(format!("AWS4{}", self.secret_key).as_bytes(), &date),
                    &self.region,
                ),
                "s3",
            ),
            "aws4_request",
        );
        let signature = hex::encode(hmac_sha256(&signing_key, &string_to_sign));
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            self.access_key, scope, signed_headers, signature
        );
        let mut result = headers
            .into_iter()
            .filter(|(key, _)| key != "host")
            .collect::<Vec<_>>();
        result.push(("Authorization".to_string(), authorization));
        Ok(result)
    }

    fn build_request(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        payload_hash: &str,
        extra: &[(String, String)],
    ) -> StorageResult<reqwest::RequestBuilder> {
        let url = self.object_url(key, query)?;
        let canonical_query = Self::query_string(query);
        let headers = self.sign_headers(method, &url, &canonical_query, payload_hash, extra)?;
        let method = Method::from_bytes(method.as_bytes())
            .map_err(|err| StorageError::Other(format!("无效的 S3 请求方法: {err}")))?;
        let mut builder = self.http.raw().request(method, url);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        Ok(builder)
    }

    async fn check_response(&self, response: Response) -> StorageResult<Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let text = response.text().await.unwrap_or_default();
        let message = if text.is_empty() {
            format!("S3 请求失败: {status}")
        } else {
            text.chars().take(500).collect::<String>()
        };
        Err(match status {
            StatusCode::UNAUTHORIZED => StorageError::Auth(message),
            StatusCode::FORBIDDEN => StorageError::PermissionDenied(message),
            StatusCode::NOT_FOUND => StorageError::NotFound(message),
            StatusCode::CONFLICT => StorageError::AlreadyExists(message),
            StatusCode::TOO_MANY_REQUESTS => StorageError::RateLimited {
                message,
                retry_after: None,
            },
            _ => StorageError::api(status.as_u16(), message),
        })
    }

    async fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        payload_hash: &str,
        extra: &[(String, String)],
    ) -> StorageResult<Response> {
        let response = self
            .http
            .send(|| {
                let builder = self
                    .build_request(method, key, query, payload_hash, extra)
                    .expect("S3 请求参数已在调用前校验");
                if method == "PUT" || method == "POST" {
                    builder.header(CONTENT_LENGTH, 0)
                } else {
                    builder
                }
            })
            .await?;
        self.check_response(response).await
    }

    async fn head_object(&self, key: &str) -> StorageResult<S3Head> {
        let response = self.send("HEAD", key, &[], EMPTY_SHA256, &[]).await?;
        Ok(S3Head::from_response(&response))
    }

    async fn delete_key(&self, key: &str) -> StorageResult<()> {
        let response = self.send("DELETE", key, &[], EMPTY_SHA256, &[]).await?;
        let _ = response.bytes().await;
        Ok(())
    }

    async fn list_page(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        token: Option<&str>,
    ) -> StorageResult<ListPage> {
        let mut query = vec![
            ("list-type".to_string(), "2".to_string()),
            ("max-keys".to_string(), "1000".to_string()),
            ("prefix".to_string(), prefix.to_string()),
        ];
        if let Some(delimiter) = delimiter {
            query.push(("delimiter".to_string(), delimiter.to_string()));
        }
        if let Some(token) = token {
            query.push(("continuation-token".to_string(), token.to_string()));
        }
        query.sort_by(|a, b| a.0.cmp(&b.0));
        let response = self.send("GET", "", &query, EMPTY_SHA256, &[]).await?;
        let xml = response.text().await.map_err(StorageError::from)?;
        parse_list_page(&xml)
    }

    async fn list_all_keys(&self, prefix: &str) -> StorageResult<Vec<String>> {
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let page = self.list_page(prefix, None, token.as_deref()).await?;
            keys.extend(page.files.into_iter().map(|file| file.key));
            if !page.is_truncated {
                break;
            }
            token = page.next_token;
            if token.is_none() {
                break;
            }
        }
        Ok(keys)
    }

    async fn copy_key(&self, source_key: &str, target_key: &str) -> StorageResult<()> {
        let source = format!(
            "/{}/{}",
            Self::encode_component(&self.bucket),
            Self::encode_path(source_key)
        );
        let extra = vec![("x-amz-copy-source".to_string(), source)];
        let response = self
            .send("PUT", target_key, &[], EMPTY_SHA256, &extra)
            .await?;
        let _ = response.bytes().await;
        Ok(())
    }

    async fn create_multipart_upload(&self, key: &str) -> StorageResult<String> {
        let query = vec![("uploads".to_string(), String::new())];
        let response = self.send("POST", key, &query, EMPTY_SHA256, &[]).await?;
        let xml = response.text().await.map_err(StorageError::from)?;
        parse_upload_id(&xml)
            .ok_or_else(|| StorageError::Other("S3 创建分片上传未返回 UploadId".into()))
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        data: Bytes,
    ) -> StorageResult<String> {
        let query = vec![
            ("partNumber".to_string(), part_number.to_string()),
            ("uploadId".to_string(), upload_id.to_string()),
        ];
        let response = self
            .http
            .send(|| {
                let url = self
                    .object_url(key, &query)
                    .expect("S3 分片 URL 参数已在调用前校验");
                let canonical_query = Self::query_string(&query);
                let headers = self
                    .sign_headers("PUT", &url, &canonical_query, "UNSIGNED-PAYLOAD", &[])
                    .expect("S3 分片签名参数已在调用前校验");
                let mut builder = self
                    .http
                    .raw()
                    .put(url)
                    .header(CONTENT_LENGTH, data.len())
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .body(data.clone());
                for (name, value) in headers {
                    builder = builder.header(name, value);
                }
                builder
            })
            .await?;
        let response = self.check_response(response).await?;
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_string())
            .ok_or_else(|| StorageError::Other("S3 分片上传未返回 ETag".into()))?;
        let _ = response.bytes().await;
        Ok(etag)
    }

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> StorageResult<()> {
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (number, etag) in parts {
            xml.push_str("<Part><PartNumber>");
            xml.push_str(&number.to_string());
            xml.push_str("</PartNumber><ETag>");
            xml.push_str(&xml_escape(etag));
            xml.push_str("</ETag></Part>");
        }
        xml.push_str("</CompleteMultipartUpload>");
        let payload_hash = hex::encode(Sha256::digest(xml.as_bytes()));
        let query = vec![("uploadId".to_string(), upload_id.to_string())];
        let response = self
            .build_request("POST", key, &query, &payload_hash, &[])?
            .header(CONTENT_TYPE, "application/xml")
            .body(xml)
            .send()
            .await?;
        let response = self.check_response(response).await?;
        let body = response.text().await.map_err(StorageError::from)?;
        if body.contains("<Error") {
            return Err(StorageError::Other(format!(
                "S3 合并分片失败: {}",
                body.chars().take(500).collect::<String>()
            )));
        }
        Ok(())
    }

    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) {
        let query = vec![("uploadId".to_string(), upload_id.to_string())];
        let _ = self.send("DELETE", key, &query, EMPTY_SHA256, &[]).await;
    }

    async fn upload_multipart(
        &self,
        key: &str,
        size: u64,
        mut data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<()> {
        if size > u64::MAX / MULTIPART_PART_SIZE as u64 {
            return Err(StorageError::Unsupported("S3 分片上传文件过大".into()));
        }
        let minimum_part_size = size.div_ceil(MAX_MULTIPART_PARTS) as usize;
        let part_size = MULTIPART_PART_SIZE
            .max(minimum_part_size)
            .div_ceil(1024 * 1024)
            * 1024
            * 1024;
        let upload_id = self.create_multipart_upload(key).await?;
        let result = async {
            let mut parts = Vec::new();
            let mut part_number = 1u32;
            let mut uploaded = 0u64;
            loop {
                let mut buffer = vec![0u8; part_size];
                let mut filled = 0;
                while filled < buffer.len() {
                    let read = data.read(&mut buffer[filled..]).await?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
                if filled == 0 {
                    break;
                }
                uploaded = uploaded.saturating_add(filled as u64);
                buffer.truncate(filled);
                let etag = self
                    .upload_part(key, &upload_id, part_number, Bytes::from(buffer))
                    .await?;
                parts.push((part_number, etag));
                if filled < part_size {
                    break;
                }
                part_number = part_number
                    .checked_add(1)
                    .ok_or_else(|| StorageError::Other("S3 分片编号溢出".into()))?;
                if u64::from(part_number) > MAX_MULTIPART_PARTS {
                    return Err(StorageError::Unsupported("S3 分片数量超过上限".into()));
                }
            }
            if uploaded != size {
                return Err(StorageError::Other(format!(
                    "S3 分片上传字节数不一致：声明 {size}，实际 {uploaded}"
                )));
            }
            self.complete_multipart_upload(key, &upload_id, &parts)
                .await
        }
        .await;
        if result.is_err() {
            self.abort_multipart_upload(key, &upload_id).await;
        }
        result
    }

    fn capabilities_inner(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            read: true,
            write: !self.read_only,
            range_read: true,
            rapid_upload: false,
            server_side_copy: !self.read_only,
            can_move: !self.read_only,
            quota: false,
            sha1: false,
            md5: false,
        }
    }
}

#[derive(Debug)]
struct S3Head {
    size: u64,
    modified: SystemTime,
    etag: Option<String>,
}

impl S3Head {
    fn from_response(response: &Response) -> Self {
        let size = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let modified = response
            .headers()
            .get(reqwest::header::LAST_MODIFIED)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_http_date)
            .unwrap_or_else(SystemTime::now);
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim_matches('"').to_string());
        Self {
            size,
            modified,
            etag,
        }
    }
}

#[derive(Debug, Clone)]
struct S3File {
    key: String,
    size: u64,
    modified: SystemTime,
    etag: Option<String>,
}

#[derive(Debug, Default)]
struct ListPage {
    files: Vec<S3File>,
    dirs: Vec<String>,
    is_truncated: bool,
    next_token: Option<String>,
}

fn parse_upload_id(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut current_tag = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                current_tag = event.local_name().as_ref().to_ascii_lowercase();
            }
            Ok(Event::Text(text)) if current_tag == "uploadid" => {
                return Some(xml_unescape(text.as_ref()));
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn parse_list_page(xml: &str) -> StorageResult<ListPage> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut page = ListPage::default();
    let mut in_contents = false;
    let mut in_common = false;
    let mut current_tag = String::new();
    let mut current: Option<S3File> = None;
    let mut common = String::new();
    let mut last_modified: Option<String> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.local_name().as_ref().to_ascii_lowercase();
                match name.as_str() {
                    "contents" => {
                        in_contents = true;
                        current = Some(S3File {
                            key: String::new(),
                            size: 0,
                            modified: SystemTime::now(),
                            etag: None,
                        });
                    }
                    "commonprefixes" => {
                        in_common = true;
                        common.clear();
                    }
                    _ => current_tag = name.clone(),
                }
            }
            Ok(Event::Text(text)) => {
                let value = xml_unescape(text.as_ref());
                if in_contents {
                    if let Some(file) = current.as_mut() {
                        match current_tag.as_str() {
                            "key" => file.key = value,
                            "size" => file.size = value.trim().parse().unwrap_or(0),
                            "lastmodified" => last_modified = Some(value),
                            "etag" => {
                                file.etag =
                                    Some(value.trim_matches('"').trim_matches('&').to_string())
                            }
                            _ => {}
                        }
                    }
                } else if in_common {
                    if current_tag == "prefix" {
                        common = value;
                    }
                } else {
                    match current_tag.as_str() {
                        "istruncated" => page.is_truncated = value.eq_ignore_ascii_case("true"),
                        "nextcontinuationtoken" => page.next_token = Some(value),
                        _ => {}
                    }
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name().as_ref().to_ascii_lowercase();
                match name.as_str() {
                    "contents" => {
                        if let Some(mut file) = current.take() {
                            if !file.key.is_empty() {
                                if let Some(value) = last_modified.take() {
                                    file.modified =
                                        parse_iso_date(&value).unwrap_or_else(SystemTime::now);
                                }
                                page.files.push(file);
                            }
                        }
                        in_contents = false;
                    }
                    "commonprefixes" => {
                        if !common.is_empty() {
                            page.dirs.push(common.trim_end_matches('/').to_string());
                        }
                        in_common = false;
                    }
                    _ => {}
                }
                current_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return Err(StorageError::Other(format!("S3 XML 解析失败: {err}")));
            }
            _ => {}
        }
    }
    Ok(page)
}

#[async_trait]
impl StorageProvider for S3Provider {
    fn id(&self) -> &str {
        &self.id
    }

    fn provider_type(&self) -> &'static str {
        "s3"
    }

    fn root_id(&self) -> String {
        "/".to_string()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        self.capabilities_inner()
    }

    async fn refresh_auth(&self) -> StorageResult<()> {
        self.list_page(&self.root_prefix(), Some("/"), None)
            .await
            .map(|_| ())
    }

    async fn list_dir(&self, dir_id: &str) -> StorageResult<Vec<FileMeta>> {
        let prefix = if dir_id.trim_matches('/').is_empty() {
            self.root_prefix()
        } else {
            format!("{}/", self.object_key(dir_id))
        };
        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut token: Option<String> = None;
        loop {
            let page = self.list_page(&prefix, Some("/"), token.as_deref()).await?;
            for file in page.files {
                if file.key == prefix || file.key == prefix.trim_end_matches('/') {
                    continue;
                }
                let file_id = self.id_for_key(&file.key);
                if !seen.insert(file_id.clone()) {
                    continue;
                }
                if file.key.ends_with('/') {
                    let name = Self::name_for_key(&file.key);
                    if name.is_empty() {
                        continue;
                    }
                    entries.push(
                        FileMeta::directory(file_id, name, dir_id.to_string())
                            .with_times(file.modified, file.modified)
                            .with_hash(file.etag),
                    );
                } else {
                    let name = Self::name_for_key(&file.key);
                    entries.push(
                        FileMeta::file(file_id, name, dir_id.to_string(), file.size)
                            .with_times(file.modified, file.modified)
                            .with_hash(file.etag),
                    );
                }
            }
            for dir in page.dirs {
                let file_id = self.id_for_key(&dir);
                if !seen.insert(file_id.clone()) {
                    continue;
                }
                let name = Self::name_for_key(&dir);
                if !name.is_empty() {
                    entries.push(FileMeta::directory(file_id, name, dir_id.to_string()));
                }
            }
            if !page.is_truncated {
                break;
            }
            token = page.next_token;
            if token.is_none() {
                break;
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
        if file_id.trim_matches('/').is_empty() {
            let name = if self.prefix.is_empty() {
                self.bucket.clone()
            } else {
                self.prefix
                    .rsplit('/')
                    .next()
                    .unwrap_or(&self.bucket)
                    .to_string()
            };
            return Ok(FileMeta::directory("/", name, "/"));
        }
        let key = self.object_key(file_id);
        match self.head_object(&key).await {
            Ok(head) => {
                let name = Self::name_for_key(&key);
                Ok(FileMeta::file(
                    file_id.to_string(),
                    name,
                    self.parent_id_for_key(&key),
                    head.size,
                )
                .with_times(head.modified, head.modified)
                .with_hash(head.etag))
            }
            Err(StorageError::NotFound(_)) => {
                let dir_key = format!("{key}/");
                if let Ok(head) = self.head_object(&dir_key).await {
                    let name = Self::name_for_key(&key);
                    return Ok(FileMeta::directory(
                        file_id.to_string(),
                        name,
                        self.parent_id_for_key(&key),
                    )
                    .with_times(head.modified, head.modified)
                    .with_hash(head.etag));
                }
                let page = self.list_page(&dir_key, Some("/"), None).await?;
                if page.files.is_empty() && page.dirs.is_empty() {
                    return Err(StorageError::NotFound(file_id.to_string()));
                }
                let name = Self::name_for_key(&key);
                Ok(FileMeta::directory(
                    file_id.to_string(),
                    name,
                    self.parent_id_for_key(&key),
                ))
            }
            Err(err) => Err(err),
        }
    }

    async fn read_range(&self, file_id: &str, offset: u64, length: u64) -> StorageResult<Bytes> {
        if length == 0 {
            return Ok(Bytes::new());
        }
        let key = self.object_key(file_id);
        let end = offset.saturating_add(length).saturating_sub(1);
        let response = self
            .http
            .send(|| {
                self.build_request("GET", &key, &[], EMPTY_SHA256, &[])
                    .expect("S3 Range 请求参数已在调用前校验")
                    .header(RANGE, format!("bytes={offset}-{end}"))
            })
            .await?;
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            return Ok(Bytes::new());
        }
        let response = self.check_response(response).await?;
        let data = response.bytes().await.map_err(StorageError::from)?;
        if status == StatusCode::PARTIAL_CONTENT {
            return Ok(data);
        }
        // 兼容忽略 Range 的服务端。
        let start = offset as usize;
        if start >= data.len() {
            return Ok(Bytes::new());
        }
        Ok(data.slice(start..(start + length as usize).min(data.len())))
    }

    async fn create_dir(&self, parent_id: &str, name: &str) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该 S3 存储为只读".into()));
        }
        let key = format!("{}/", self.child_key(parent_id, name));
        let response = self.send("PUT", &key, &[], EMPTY_SHA256, &[]).await?;
        let _ = response.bytes().await;
        self.get_meta(&format!("{}/{}", parent_id.trim_end_matches('/'), name))
            .await
    }

    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        data: Box<dyn AsyncRead + Unpin + Send>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该 S3 存储为只读".into()));
        }
        let key = self.child_key(parent_id, name);
        if size > MULTIPART_THRESHOLD {
            self.upload_multipart(&key, size, data).await?;
            return self
                .get_meta(&format!("{}/{}", parent_id.trim_end_matches('/'), name))
                .await;
        }
        let url = self.object_url(&key, &[])?;
        let headers = self.sign_headers("PUT", &url, "", "UNSIGNED-PAYLOAD", &[])?;
        let stream = tokio_util::io::ReaderStream::new(data);
        let body = reqwest::Body::wrap_stream(stream);
        let mut builder = self
            .http
            .raw()
            .put(url)
            .header(CONTENT_LENGTH, size)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(body);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let response = builder.send().await?;
        let response = self.check_response(response).await?;
        let _ = response.bytes().await;
        self.get_meta(&format!("{}/{}", parent_id.trim_end_matches('/'), name))
            .await
    }

    async fn delete(&self, file_id: &str) -> StorageResult<()> {
        if file_id.trim_matches('/').is_empty() {
            return Err(StorageError::PermissionDenied(
                "不能删除 S3 存储根目录".into(),
            ));
        }
        let meta = self.get_meta(file_id).await?;
        if meta.is_dir {
            let prefix = self.object_key_dir(file_id);
            for key in self.list_all_keys(&prefix).await? {
                self.delete_key(&key).await?;
            }
        } else {
            self.delete_key(&self.object_key(file_id)).await?;
        }
        Ok(())
    }

    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该 S3 存储为只读".into()));
        }
        let meta = self.get_meta(file_id).await?;
        let name = new_name.unwrap_or(&meta.name).to_string();
        if meta.is_dir {
            let source_prefix = self.object_key_dir(file_id);
            let target_prefix = format!("{}/", self.child_key(target_parent_id, &name));
            for key in self.list_all_keys(&source_prefix).await? {
                let relative = key.strip_prefix(&source_prefix).unwrap_or(&key);
                self.copy_key(&key, &format!("{target_prefix}{relative}"))
                    .await?;
            }
            for key in self.list_all_keys(&source_prefix).await? {
                self.delete_key(&key).await?;
            }
            return self
                .get_meta(&format!(
                    "{}/{}",
                    target_parent_id.trim_end_matches('/'),
                    name
                ))
                .await;
        }
        let source_key = self.object_key(file_id);
        let target_key = self.child_key(target_parent_id, &name);
        self.copy_key(&source_key, &target_key).await?;
        self.delete_key(&source_key).await?;
        self.get_meta(&format!(
            "{}/{}",
            target_parent_id.trim_end_matches('/'),
            name
        ))
        .await
    }

    async fn copy_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> StorageResult<FileMeta> {
        if self.read_only {
            return Err(StorageError::PermissionDenied("该 S3 存储为只读".into()));
        }
        let meta = self.get_meta(file_id).await?;
        if meta.is_dir {
            return Err(StorageError::Unsupported(
                "S3 目录复制由上层递归处理".into(),
            ));
        }
        let name = new_name.unwrap_or(&meta.name);
        let source_key = self.object_key(file_id);
        let target_key = self.child_key(target_parent_id, name);
        self.copy_key(&source_key, &target_key).await?;
        self.get_meta(&format!(
            "{}/{}",
            target_parent_id.trim_end_matches('/'),
            name
        ))
        .await
    }

    async fn quota(&self) -> StorageResult<crate::storage::traits::Quota> {
        Err(StorageError::Unsupported("S3 不提供统一容量配额".into()))
    }

    fn clone_box(&self) -> Box<dyn StorageProvider> {
        Box::new(Self {
            id: self.id.clone(),
            endpoint: self.endpoint.clone(),
            region: self.region.clone(),
            bucket: self.bucket.clone(),
            access_key: self.access_key.clone(),
            secret_key: self.secret_key.clone(),
            session_token: self.session_token.clone(),
            path_style: self.path_style,
            prefix: self.prefix.clone(),
            read_only: self.read_only,
            http: self.http.clone(),
        })
    }
}

fn hmac_sha256(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn normalize_header(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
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

fn parse_http_date(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc2822(value.trim())
        .ok()
        .map(|date| system_from_chrono(date.with_timezone(&Utc)))
}

fn parse_iso_date(value: &str) -> Option<SystemTime> {
    DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|date| system_from_chrono(date.with_timezone(&Utc)))
}

fn system_from_chrono(date: DateTime<Utc>) -> SystemTime {
    let secs = date.timestamp();
    if secs >= 0 {
        UNIX_EPOCH + std::time::Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH - std::time::Duration::from_secs((-secs) as u64)
    }
}

pub fn caps_preview() -> ProviderCapabilities {
    ProviderCapabilities {
        read: true,
        write: true,
        range_read: true,
        rapid_upload: false,
        server_side_copy: true,
        can_move: true,
        quota: false,
        sha1: false,
        md5: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(path_style: bool, prefix: &str) -> S3Provider {
        let http = HttpClient::new(&crate::config::PerformanceConfig::default(), 0).unwrap();
        S3Provider::new(
            "s3",
            &serde_json::json!({
                "endpoint": "https://s3.example.com/base",
                "region": "us-east-1",
                "bucket": "demo",
                "access_key": "AKIA",
                "secret_key": "secret",
                "path_style": path_style,
                "prefix": prefix
            }),
            http,
        )
        .unwrap()
    }

    #[test]
    fn builds_path_style_urls_and_maps_ids() {
        let p = provider(true, "root");
        assert_eq!(
            p.object_url("root/a b.txt", &[]).unwrap().as_str(),
            "https://s3.example.com/base/demo/root/a%20b.txt"
        );
        assert_eq!(p.id_for_key("root/a/b.txt"), "/a/b.txt");
        assert_eq!(p.object_key("/a/b.txt"), "root/a/b.txt");
        assert_eq!(p.object_key_dir("/a"), "root/a/");
        assert_eq!(p.child_key("/a", "b"), "root/a/b");
    }

    #[test]
    fn builds_virtual_host_urls() {
        let p = provider(false, "");
        assert_eq!(
            p.object_url("a.txt", &[]).unwrap().as_str(),
            "https://demo.s3.example.com/base/a.txt"
        );
    }

    #[test]
    fn parses_list_objects_v2() {
        let xml = r#"<?xml version="1.0"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <IsTruncated>false</IsTruncated>
  <Contents><Key>root/a.txt</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>&quot;abc&quot;</ETag><Size>12</Size></Contents>
  <CommonPrefixes><Prefix>root/dir/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
        let page = parse_list_page(xml).unwrap();
        assert_eq!(page.files.len(), 1);
        assert_eq!(page.files[0].key, "root/a.txt");
        assert_eq!(page.files[0].size, 12);
        assert_eq!(page.files[0].etag.as_deref(), Some("abc"));
        assert_eq!(page.dirs, vec!["root/dir"]);
        assert!(!page.is_truncated);
    }

    #[test]
    fn signs_requests_with_expected_headers() {
        let p = provider(true, "");
        let url = p.object_url("a.txt", &[]).unwrap();
        let headers = p.sign_headers("GET", &url, "", EMPTY_SHA256, &[]).unwrap();
        let authorization = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.clone())
            .expect("应生成 Authorization");
        assert!(authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIA/"));
        assert!(authorization.contains("/us-east-1/s3/aws4_request"));
        assert!(headers.iter().any(|(name, _)| name == "x-amz-date"));
        assert!(headers.iter().all(|(name, _)| name != "host"));
    }
}
