//! S3 适配器端到端回环测试：用内存版 S3 兼容端点验证请求、分页响应和对象操作。

use axum::body::to_bytes;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::Router;
use bytes::Bytes;
use flux_drive2::config::PerformanceConfig;
use flux_drive2::storage::s3::S3Provider;
use flux_drive2::storage::traits::StorageProvider;
use flux_drive2::utils::error::StorageError;
use flux_drive2::utils::http_client::HttpClient;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

type MultipartParts = Arc<Mutex<BTreeMap<String, BTreeMap<u32, Vec<u8>>>>>;

#[derive(Clone)]
struct MockS3 {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    uploads: MultipartParts,
    next_upload: Arc<AtomicU64>,
}

async fn list_objects(
    State(state): State<MockS3>,
    Path(bucket): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if bucket != "bucket" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let objects = state.objects.lock().await;
    let prefix = query.get("prefix").cloned().unwrap_or_default();
    let delimiter = query.get("delimiter").cloned();
    let mut files = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    for (key, data) in objects.iter() {
        if !key.starts_with(&prefix) || (delimiter.is_some() && key == &prefix) {
            continue;
        }
        let rest = &key[prefix.len()..];
        if let Some(delimiter) = &delimiter {
            if let Some(index) = rest.find(delimiter) {
                dirs.insert(format!("{prefix}{}", &rest[..index + delimiter.len()]));
                continue;
            }
        }
        if !key.ends_with('/') || delimiter.is_none() {
            files.insert(key.clone(), data.len());
        }
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>bucket</Name><Prefix>",
    );
    xml.push_str(&xml_escape(&prefix));
    xml.push_str("</Prefix><IsTruncated>false</IsTruncated>");
    for (key, size) in files {
        xml.push_str("<Contents><Key>");
        xml.push_str(&xml_escape(&key));
        xml.push_str(
            "</Key><LastModified>2026-01-02T03:04:05.000Z</LastModified><ETag>&quot;etag-",
        );
        xml.push_str(&size.to_string());
        xml.push_str("&quot;</ETag><Size>");
        xml.push_str(&size.to_string());
        xml.push_str("</Size></Contents>");
    }
    for dir in dirs {
        xml.push_str("<CommonPrefixes><Prefix>");
        xml.push_str(&xml_escape(&dir));
        xml.push_str("</Prefix></CommonPrefixes>");
    }
    xml.push_str("</ListBucketResult>");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml")
        .body(axum::body::Body::from(xml))
        .unwrap()
}

async fn object(
    State(state): State<MockS3>,
    Path((bucket, key)): Path<(String, String)>,
    request: Request,
) -> Response {
    if bucket != "bucket" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let method = request.method().clone();
    let headers = request.headers().clone();
    let query = request.uri().query().unwrap_or_default().to_string();
    if matches!(method, axum::http::Method::PUT | axum::http::Method::POST)
        && !headers.contains_key(header::CONTENT_LENGTH)
    {
        return StatusCode::LENGTH_REQUIRED.into_response();
    }
    let body = to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap_or_default();

    if method == axum::http::Method::POST {
        return complete_or_create_upload(&state, &key, &query, body).await;
    }

    let mut objects = state.objects.lock().await;
    match method {
        axum::http::Method::HEAD => match objects.get(&key) {
            Some(data) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, data.len())
                .header(header::ETAG, format!("\"etag-{}\"", data.len()))
                .header(header::LAST_MODIFIED, "Fri, 02 Jan 2026 03:04:05 GMT")
                .body(axum::body::Body::empty())
                .unwrap(),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        axum::http::Method::GET => {
            let Some(data) = objects.get(&key).cloned() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                if let Some((start, end)) = parse_range(range) {
                    if start >= data.len() {
                        return Response::builder()
                            .status(StatusCode::RANGE_NOT_SATISFIABLE)
                            .header(header::CONTENT_RANGE, format!("bytes */{}", data.len()))
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    let end = end.min(data.len().saturating_sub(1));
                    let chunk = data[start..=end].to_vec();
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{}", data.len()),
                        )
                        .body(axum::body::Body::from(chunk))
                        .unwrap();
                }
            }
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, data.len())
                .body(axum::body::Body::from(data))
                .unwrap()
        }
        axum::http::Method::PUT => {
            if let Some(part_number) = query_param(&query, "partNumber") {
                let Some(upload_id) = query_param(&query, "uploadId") else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let Ok(part_number) = part_number.parse() else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let mut uploads = state.uploads.lock().await;
                let Some(parts) = uploads.get_mut(&upload_id) else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                parts.insert(part_number, body.to_vec());
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::ETAG, format!("\"part-{part_number}\""))
                    .body(axum::body::Body::empty())
                    .unwrap();
            }
            if let Some(source) = headers
                .get("x-amz-copy-source")
                .and_then(|value| value.to_str().ok())
            {
                let source = source.trim_start_matches('/');
                let Some((_, source_key)) = source.split_once('/') else {
                    return StatusCode::BAD_REQUEST.into_response();
                };
                let Some(data) = objects.get(source_key).cloned() else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                objects.insert(key, data);
            } else {
                objects.insert(key, body.to_vec());
            }
            StatusCode::OK.into_response()
        }
        axum::http::Method::DELETE => {
            if let Some(upload_id) = query_param(&query, "uploadId") {
                state.uploads.lock().await.remove(&upload_id);
            } else {
                objects.remove(&key);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn complete_or_create_upload(
    state: &MockS3,
    key: &str,
    query: &str,
    _body: Bytes,
) -> Response {
    if query_param(query, "uploads").is_some() {
        let id = format!(
            "upload-{}",
            state.next_upload.fetch_add(1, Ordering::Relaxed)
        );
        state
            .uploads
            .lock()
            .await
            .insert(id.clone(), BTreeMap::new());
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/xml")
            .body(axum::body::Body::from(format!(
                "<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
            )))
            .unwrap();
    }
    let Some(upload_id) = query_param(query, "uploadId") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let mut uploads = state.uploads.lock().await;
    let Some(parts) = uploads.remove(&upload_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut data = Vec::new();
    for bytes in parts.into_values() {
        data.extend_from_slice(&bytes);
    }
    state.objects.lock().await.insert(key.to_string(), data);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/xml")
        .body(axum::body::Body::from(
            "<CompleteMultipartUploadResult><ETag>\"multipart\"</ETag></CompleteMultipartUploadResult>",
        ))
        .unwrap()
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| value.to_string())
    })
}

fn parse_range(value: &str) -> Option<(usize, usize)> {
    let value = value.strip_prefix("bytes=")?;
    let (start, end) = value.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

async fn start_mock() -> (MockS3, String) {
    let state = MockS3 {
        objects: Arc::new(Mutex::new(BTreeMap::new())),
        uploads: Arc::new(Mutex::new(BTreeMap::new())),
        next_upload: Arc::new(AtomicU64::new(1)),
    };
    let app = Router::new()
        .route("/{bucket}", get(list_objects))
        .route("/{bucket}/{*key}", any(object))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (state, format!("http://{address}"))
}

fn test_provider(endpoint: String) -> S3Provider {
    let http = HttpClient::new(&PerformanceConfig::default(), 0).unwrap();
    S3Provider::new(
        "s3-test",
        &serde_json::json!({
            "endpoint": endpoint,
            "bucket": "bucket",
            "region": "us-east-1",
            "access_key": "AKIA",
            "secret_key": "secret",
            "prefix": "base",
            "path_style": true
        }),
        http,
    )
    .unwrap()
}

#[tokio::test]
async fn s3_provider_roundtrip_and_range() {
    let (state, endpoint) = start_mock().await;
    let provider = test_provider(endpoint);

    provider.create_dir("/", "docs").await.unwrap();
    let root = provider.list_dir("/").await.unwrap();
    assert!(root
        .iter()
        .any(|entry| entry.name == "docs" && entry.is_dir));

    let payload = Bytes::from_static(b"hello s3 range");
    let meta = provider
        .upload_file(
            "/docs",
            "hello.txt",
            payload.len() as u64,
            Box::new(std::io::Cursor::new(payload.to_vec())),
        )
        .await
        .unwrap();
    assert_eq!(meta.size, payload.len() as u64);
    let listed = provider.list_dir("/docs").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "hello.txt");
    let ranged = provider.read_range("/docs/hello.txt", 6, 2).await.unwrap();
    assert_eq!(&ranged[..], b"s3");

    let copied = provider
        .copy_file("/docs/hello.txt", "/docs", Some("copy.txt"))
        .await
        .unwrap();
    assert_eq!(copied.name, "copy.txt");
    let moved = provider
        .move_file("/docs/copy.txt", "/docs", Some("moved.txt"))
        .await
        .unwrap();
    assert_eq!(moved.name, "moved.txt");
    assert!(matches!(
        provider.get_meta("/docs/copy.txt").await,
        Err(StorageError::NotFound(_))
    ));

    provider.delete("/docs").await.unwrap();
    assert!(matches!(
        provider.get_meta("/docs").await,
        Err(StorageError::NotFound(_))
    ));
    assert!(state.objects.lock().await.is_empty());
}

#[tokio::test]
async fn s3_provider_multipart_upload_roundtrip() {
    let (state, endpoint) = start_mock().await;
    let provider = test_provider(endpoint);

    let size = 17 * 1024 * 1024 + 3;
    let payload = (0..size)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let meta = provider
        .upload_file(
            "/",
            "large.bin",
            size as u64,
            Box::new(std::io::Cursor::new(payload.clone())),
        )
        .await
        .unwrap();
    assert_eq!(meta.size, size as u64);
    assert_eq!(
        state.objects.lock().await.get("base/large.bin"),
        Some(&payload)
    );

    let tail = provider
        .read_range("/large.bin", size as u64 - 4, 4)
        .await
        .unwrap();
    assert_eq!(&tail[..], &payload[size - 4..]);
}
