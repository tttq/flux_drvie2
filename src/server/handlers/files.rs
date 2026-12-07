//! 文件浏览、上传下载与文件操作（管理后台文件管理器）。

use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::utils::error::FluxError;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::StreamExt;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio_util::io::StreamReader;

#[derive(Debug, Deserialize)]
pub struct PathQuery {
    #[serde(default = "root")]
    pub path: String,
}

fn root() -> String {
    "/".into()
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    #[serde(default = "root")]
    pub path: String,
    pub q: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    pub dir: String,
    pub name: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize)]
pub struct MkdirInput {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct RenameInput {
    pub path: String,
    pub new_name: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteInput {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct TransferInput {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub overwrite: bool,
}

pub async fn list(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<PathQuery>,
) -> ApiResult<Value> {
    let node = state.vfs.resolve_path(&query.path).await?;
    if !node.is_dir {
        return Err(FluxError::Invalid("目标不是目录".into()).into());
    }
    let entries = state.vfs.readdir(node.inode).await?;
    ok(json!({ "node": node, "entries": entries, "path": query.path }))
}

pub async fn stat(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<PathQuery>,
) -> ApiResult<Value> {
    let node = state.vfs.resolve_path(&query.path).await?;
    ok(json!(node))
}

pub async fn search(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<SearchQuery>,
) -> ApiResult<Value> {
    let root_node = state.vfs.resolve_path(&query.path).await?;
    if !root_node.is_dir {
        return Err(FluxError::Invalid("搜索起点不是目录".into()).into());
    }
    let keyword = query.q.to_lowercase();
    let limit = query.limit.unwrap_or(100).min(500);
    let mut results = Vec::new();
    let mut queue = vec![root_node.inode];
    let mut visited = 0usize;
    // 防止在超大云盘上无界递归；命中上限后返回已找到的结果。
    const MAX_VISITED_DIRS: usize = 10_000;
    while let Some(inode) = queue.pop() {
        if results.len() >= limit || visited >= MAX_VISITED_DIRS {
            break;
        }
        visited += 1;
        let children = match state.vfs.readdir(inode).await {
            Ok(children) => children,
            Err(_) => continue,
        };
        for child in children {
            if child.name.to_lowercase().contains(&keyword) {
                results.push(child.clone());
                if results.len() >= limit {
                    break;
                }
            }
            if child.is_dir {
                queue.push(child.inode);
            }
        }
    }
    ok(json!({ "results": results, "count": results.len() }))
}

pub async fn download(
    State(state): State<ServerState>,
    _auth: AuthUser,
    headers_in: HeaderMap,
    Query(query): Query<PathQuery>,
) -> Response {
    let node = match state.vfs.resolve_path(&query.path).await {
        Ok(node) => node,
        Err(err) => return crate::server::middleware::ApiError(err).into_response(),
    };
    if node.is_dir {
        return crate::server::middleware::ApiError(FluxError::Invalid(
            "不能下载目录，请打包后下载".into(),
        ))
        .into_response();
    }
    let range = headers_in
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_single_range(value, node.size));
    let (start, length, status) = match range {
        Some(Ok((start, end))) => (
            start,
            end.saturating_sub(start).saturating_add(1),
            StatusCode::PARTIAL_CONTENT,
        ),
        Some(Err(())) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{}", node.size)) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            return response;
        }
        None => (0, node.size, StatusCode::OK),
    };
    let stream = match state.vfs.read_stream(node.inode, start, length).await {
        Ok(stream) => stream,
        Err(err) => return crate::server::middleware::ApiError(err).into_response(),
    };
    let encoded = utf8_percent_encode(&node.name, NON_ALPHANUMERIC).to_string();
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(
            mime_guess::from_path(&node.name)
                .first_or_octet_stream()
                .as_ref(),
        )
        .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).unwrap(),
    );
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(value) = HeaderValue::from_str(&format!(
            "bytes {}-{}/{}",
            start,
            start.saturating_add(length).saturating_sub(1),
            node.size
        )) {
            headers.insert(header::CONTENT_RANGE, value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{}", encoded)) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

/// 返回闭区间；空文件或越界返回 Err（调用方响应 416）。
fn parse_single_range(value: &str, size: u64) -> Option<Result<(u64, u64), ()>> {
    let value = value.trim();
    let rest = value.strip_prefix("bytes=")?;
    if rest.contains(',') {
        return None;
    }
    let (start, end) = rest.split_once('-')?;
    if size == 0 {
        return Some(Err(()));
    }
    if start.is_empty() {
        let suffix: u64 = end.trim().parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = size.saturating_sub(suffix);
        return Some(Ok((start, size - 1)));
    }
    let start: u64 = start.trim().parse().ok()?;
    if start >= size {
        return Some(Err(()));
    }
    let end = if end.trim().is_empty() {
        size - 1
    } else {
        end.trim().parse::<u64>().ok()?.min(size - 1)
    };
    if end < start {
        return Some(Err(()));
    }
    Some(Ok((start, end)))
}

pub async fn upload(
    State(state): State<ServerState>,
    auth: AuthUser,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> ApiResult<Value> {
    let parent = state.vfs.resolve_path(&query.dir).await?;
    if !parent.is_dir {
        return Err(FluxError::Invalid("上传目标不是目录".into()).into());
    }
    let stream = body
        .into_data_stream()
        .map(|chunk| chunk.map_err(|err| std::io::Error::other(err.to_string())));
    let mut reader = StreamReader::new(stream);
    let node = state
        .vfs
        .put_stream(
            parent.inode,
            &query.name,
            &mut reader,
            query.overwrite,
            "api",
        )
        .await?;
    crate::server::middleware::audit(
        &state,
        &auth.username,
        "upload",
        &format!("{} -> {}/{}", node.name, query.dir, query.name),
    )
    .await;
    ok(json!(node))
}

pub async fn mkdir(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<MkdirInput>,
) -> ApiResult<Value> {
    let node = state
        .vfs
        .mkdir_path(
            &input.path,
            state.cfg.mount.dir_mode(),
            state.cfg.mount.default_uid,
            state.cfg.mount.default_gid,
            "api",
        )
        .await?;
    crate::server::middleware::audit(&state, &auth.username, "mkdir", &input.path).await;
    ok(json!(node))
}

pub async fn rename(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<RenameInput>,
) -> ApiResult<Value> {
    let node = state.vfs.resolve_path(&input.path).await?;
    let parent_path = parent_of(&input.path);
    let parent = state.vfs.resolve_path(&parent_path).await?;
    state
        .vfs
        .rename(
            parent.inode,
            &node.name,
            parent.inode,
            &input.new_name,
            "api",
        )
        .await?;
    crate::server::middleware::audit(
        &state,
        &auth.username,
        "rename",
        &format!("{} -> {}", input.path, input.new_name),
    )
    .await;
    ok(json!({ "ok": true }))
}

pub async fn delete(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<DeleteInput>,
) -> ApiResult<Value> {
    state.vfs.delete_path(&input.path, "api").await?;
    crate::server::middleware::audit(&state, &auth.username, "delete", &input.path).await;
    ok(json!({ "ok": true }))
}

pub async fn copy(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<TransferInput>,
) -> ApiResult<Value> {
    let src = state.vfs.resolve_path(&input.source).await?;
    let (parent_path, name) = split_parent(&input.target);
    let parent = state.vfs.resolve_path(&parent_path).await?;
    let node = state
        .vfs
        .copy_entry(src.inode, parent.inode, &name, input.overwrite, None, "api")
        .await?;
    crate::server::middleware::audit(
        &state,
        &auth.username,
        "copy",
        &format!("{} -> {}", input.source, input.target),
    )
    .await;
    ok(json!(node))
}

pub async fn move_entry(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<TransferInput>,
) -> ApiResult<Value> {
    let src = state.vfs.resolve_path(&input.source).await?;
    let (parent_path, name) = split_parent(&input.target);
    let parent = state.vfs.resolve_path(&parent_path).await?;
    if src.mount_id == parent.mount_id {
        state
            .vfs
            .rename(src.parent_inode, &src.name, parent.inode, &name, "api")
            .await?;
    } else {
        state
            .vfs
            .copy_entry(src.inode, parent.inode, &name, input.overwrite, None, "api")
            .await?;
        state.vfs.delete_path(&input.source, "api").await?;
    }
    crate::server::middleware::audit(
        &state,
        &auth.username,
        "move",
        &format!("{} -> {}", input.source, input.target),
    )
    .await;
    ok(json!({ "ok": true }))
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

#[allow(dead_code)]
fn _local_path(path: &str) -> PathBuf {
    PathBuf::from(path)
}
