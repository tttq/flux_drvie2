//! WebDAV 服务：PROPFIND / MKCOL / GET / HEAD / PUT / DELETE / MOVE / COPY /
//! PROPPATCH / LOCK / UNLOCK / OPTIONS，支持 Range 断点续传与独立用户体系。

use crate::config::{normalize_mount_path, AppConfig};
use crate::core::vfs::VfsCore;
use crate::utils::db::{ms_to_system, Db};
use crate::utils::error::FluxError;
use argon2::{Argon2, PasswordHash, PasswordVerifier};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use base64::Engine;
use chrono::SecondsFormat;
use futures::StreamExt;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::io::StreamReader;

const DAV_XML: &str = "application/xml; charset=utf-8";
const PATH_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

#[derive(Clone)]
pub(crate) struct DavState {
    vfs: VfsCore,
    db: Db,
    cfg: Arc<AppConfig>,
    base: String,
    enabled: Arc<AtomicBool>,
    locks: Arc<Mutex<HashMap<String, LockInfo>>>,
}

#[derive(Debug, Clone, Serialize)]
struct WebDavUser {
    username: String,
    root_path: String,
    read_only: bool,
    anonymous: bool,
}

#[derive(Debug, Clone)]
struct LockInfo {
    token: String,
    owner: String,
    username: String,
    expires_at: Instant,
    depth_infinity: bool,
}

impl LockInfo {
    fn expired(&self) -> bool {
        Instant::now() >= self.expires_at
    }
}

pub(crate) fn state(vfs: VfsCore, enabled: Arc<AtomicBool>) -> DavState {
    let cfg = Arc::new(vfs.config().clone());
    let base = normalize_mount_path(&cfg.webdav.path);
    DavState {
        db: vfs.db().clone(),
        vfs,
        cfg,
        base,
        enabled,
        locks: Arc::new(Mutex::new(HashMap::new())),
    }
}

pub(crate) fn base_path(vfs: &VfsCore) -> String {
    normalize_mount_path(&vfs.config().webdav.path)
}

pub(crate) async fn dispatch(
    state: DavState,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    handle(State(state), method, uri, headers, body).await
}

pub fn router(vfs: VfsCore) -> Router {
    let enabled = Arc::new(AtomicBool::new(true));
    let base = base_path(&vfs);
    let state = state(vfs, enabled);
    let mut router = Router::new().route(&base, any(handle));
    router = router.route(&format!("{base}/"), any(handle));
    router = router.route(&format!("{base}/{{*path}}"), any(handle));
    router.with_state(state).layer(DefaultBodyLimit::disable())
}

async fn handle(
    State(state): State<DavState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !state.enabled.load(Ordering::Relaxed) {
        return json_error(StatusCode::NOT_FOUND, "WebDAV 未启用");
    }
    let Some(user) = authenticate(&state, &headers).await else {
        let mut response = Response::new(Body::from("需要认证"));
        *response.status_mut() = StatusCode::UNAUTHORIZED;
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"FluxDrive\""),
        );
        return response;
    };
    let url_path = match extract_path(&state, uri.path()) {
        Some(path) => path,
        None => return json_error(StatusCode::NOT_FOUND, "路径不在 WebDAV 根目录下"),
    };
    let path = user_path(&user.root_path, &url_path);
    match method.as_str() {
        "OPTIONS" => options_response(),
        "PROPFIND" => propfind(&state, &user, &path, &url_path, &headers).await,
        "GET" | "HEAD" => get_file(&state, &user, &path, &headers, method == Method::HEAD).await,
        "PUT" => put_file(&state, &user, &path, &headers, body).await,
        "MKCOL" => mkcol(&state, &user, &path, &headers, body).await,
        "DELETE" => delete(&state, &user, &path, &headers).await,
        "MOVE" => move_or_copy(&state, &user, &path, &headers, true).await,
        "COPY" => move_or_copy(&state, &user, &path, &headers, false).await,
        "PROPPATCH" => proppatch(&state, &user, &path, &headers, body).await,
        "LOCK" => lock(&state, &user, &path, &headers, body).await,
        "UNLOCK" => unlock(&state, &user, &path, &headers).await,
        _ => json_error(StatusCode::METHOD_NOT_ALLOWED, "不支持的方法"),
    }
}

fn extract_path(state: &DavState, uri_path: &str) -> Option<String> {
    let decoded = percent_decode_str(uri_path).decode_utf8_lossy().to_string();
    if state.base == "/" {
        return Some(normalize_mount_path(&decoded));
    }
    if decoded == state.base {
        return Some("/".to_string());
    }
    let prefix = format!("{}/", state.base);
    if let Some(rest) = decoded.strip_prefix(&prefix) {
        return Some(format!("/{}", rest.trim_start_matches('/')));
    }
    None
}

fn user_path(root: &str, url_path: &str) -> String {
    let root = normalize_mount_path(root);
    let rel = normalize_mount_path(url_path);
    if root == "/" {
        rel
    } else if rel == "/" {
        root
    } else {
        normalize_mount_path(&format!("{root}{rel}"))
    }
}

async fn authenticate(state: &DavState, headers: &HeaderMap) -> Option<WebDavUser> {
    let header_value = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if let Some(value) = header_value {
        let encoded = value
            .strip_prefix("Basic ")
            .or_else(|| value.strip_prefix("basic "))?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .ok()?;
        let decoded = String::from_utf8(decoded).ok()?;
        let (username, password) = decoded.split_once(':')?;
        let row = sqlx::query(
            "SELECT username, password_hash, root_path, read_only, enabled FROM webdav_users WHERE username = ?",
        )
        .bind(username)
        .fetch_optional(state.db.pool())
        .await
        .ok()??;
        use sqlx::Row;
        let enabled: i64 = row.get("enabled");
        if enabled == 0 {
            return None;
        }
        let hash: String = row.get("password_hash");
        if !verify_password(&hash, password) {
            return None;
        }
        return Some(WebDavUser {
            username: row.get("username"),
            root_path: row.get("root_path"),
            read_only: row.get::<i64, _>("read_only") != 0,
            anonymous: false,
        });
    }
    if state.cfg.webdav.enable_anonymous {
        return Some(WebDavUser {
            username: "anonymous".into(),
            root_path: normalize_mount_path(&state.cfg.webdav.anonymous_root),
            read_only: state.cfg.webdav.anonymous_read_only || state.cfg.mount.read_only,
            anonymous: true,
        });
    }
    None
}

fn verify_password(hash: &str, password: &str) -> bool {
    if hash.starts_with("$argon2") {
        return PasswordHash::new(hash)
            .map(|parsed| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &parsed)
                    .is_ok()
            })
            .unwrap_or(false);
    }
    if let Some(plain) = hash.strip_prefix("plain:") {
        return plain == password;
    }
    false
}

fn options_response() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::ALLOW,
        HeaderValue::from_static(
            "OPTIONS, GET, HEAD, PUT, DELETE, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, LOCK, UNLOCK",
        ),
    );
    headers.insert("DAV", HeaderValue::from_static("1, 2"));
    headers.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response
}

async fn propfind(
    state: &DavState,
    user: &WebDavUser,
    path: &str,
    url_path: &str,
    headers: &HeaderMap,
) -> Response {
    let depth = headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1")
        .to_ascii_lowercase();
    let node = match state.vfs.resolve_path(path).await {
        Ok(node) => node,
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::NOT_FOUND, "资源不存在"),
        Err(err) => return error_response(err),
    };
    let mut nodes = vec![node.clone()];
    if node.is_dir && depth != "0" {
        let unlimited = depth == "infinity";
        let mut queue = vec![(node.inode, 1usize)];
        let max_entries = if unlimited {
            state.cfg.webdav.max_depth_infinity_entries
        } else {
            usize::MAX
        };
        while let Some((inode, level)) = queue.pop() {
            if !unlimited && level > 1 {
                break;
            }
            if nodes.len() >= max_entries {
                break;
            }
            if let Ok(children) = state.vfs.readdir(inode).await {
                for child in children {
                    if nodes.len() >= max_entries {
                        break;
                    }
                    if child.is_dir && unlimited {
                        queue.push((child.inode, level + 1));
                    }
                    nodes.push(child);
                }
            }
        }
    }

    let mut custom_props: HashMap<i64, Vec<(String, String)>> = HashMap::new();
    if let Ok(rows) = sqlx::query("SELECT inode, name, value FROM file_props")
        .fetch_all(state.db.pool())
        .await
    {
        use sqlx::Row;
        for row in rows {
            custom_props
                .entry(row.get::<i64, _>("inode"))
                .or_default()
                .push((row.get("name"), row.get("value")));
        }
    }

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:multistatus xmlns:D=\"DAV:\">\n",
    );
    for item in &nodes {
        let href = href_for(&user.root_path, &item.path, item.is_dir, &state.base);
        let lock = find_lock(state, &item.path);
        xml.push_str("<D:response><D:href>");
        xml.push_str(&xml_escape(&href));
        xml.push_str("</D:href><D:propstat><D:prop>");
        let props = custom_props
            .get(&item.inode)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        xml.push_str(&prop_xml(item, lock.as_ref(), props));
        xml.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>\n");
    }
    xml.push_str("</D:multistatus>");
    let _ = url_path;
    xml_response(StatusCode::MULTI_STATUS, xml)
}

fn prop_xml(
    node: &crate::core::vfs::VfsNode,
    lock: Option<&LockInfo>,
    custom_props: &[(String, String)],
) -> String {
    let modified = chrono::DateTime::<chrono::Utc>::from(ms_to_system(node.modified_at));
    let created = chrono::DateTime::<chrono::Utc>::from(ms_to_system(node.created_at));
    let content_type = if node.is_dir {
        "httpd/unix-directory".to_string()
    } else {
        mime_guess::from_path(&node.name)
            .first_or_octet_stream()
            .to_string()
    };
    let etag = format!("\"{}-{}\"", node.inode, node.modified_at);
    let mut out = String::new();
    out.push_str("<D:displayname>");
    out.push_str(&xml_escape(&node.name));
    out.push_str("</D:displayname>");
    if node.is_dir {
        out.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
    } else {
        out.push_str("<D:resourcetype/>");
        out.push_str(&format!(
            "<D:getcontentlength>{}</D:getcontentlength>",
            node.size
        ));
    }
    out.push_str(&format!(
        "<D:getlastmodified>{}</D:getlastmodified>",
        modified.to_rfc2822()
    ));
    out.push_str(&format!(
        "<D:creationdate>{}</D:creationdate>",
        created.to_rfc3339_opts(SecondsFormat::Secs, true)
    ));
    out.push_str(&format!(
        "<D:getcontenttype>{}</D:getcontenttype>",
        content_type
    ));
    out.push_str(&format!("<D:getetag>{}</D:getetag>", xml_escape(&etag)));
    out.push_str("<D:supportedlock><D:lockentry><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype></D:lockentry></D:supportedlock>");
    out.push_str("<D:lockdiscovery>");
    if let Some(lock) = lock {
        out.push_str(&active_lock_xml(lock));
    }
    out.push_str("</D:lockdiscovery>");
    for (name, value) in custom_props {
        out.push_str("<D:");
        out.push_str(&xml_escape(name));
        out.push('>');
        out.push_str(&xml_escape(value));
        out.push_str("</D:");
        out.push_str(&xml_escape(name));
        out.push('>');
    }
    out
}

fn active_lock_xml(lock: &LockInfo) -> String {
    let remaining = lock
        .expires_at
        .saturating_duration_since(Instant::now())
        .as_secs()
        .max(1);
    format!(
        "<D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>{}</D:depth><D:owner>{}</D:owner><D:timeout>Second-{}</D:timeout><D:locktoken><D:href>{}</D:href></D:locktoken></D:activelock>",
        if lock.depth_infinity { "infinity" } else { "0" },
        xml_escape(&lock.owner),
        remaining,
        xml_escape(&lock.token)
    )
}

fn href_for(root: &str, node_path: &str, is_dir: bool, base: &str) -> String {
    let root = normalize_mount_path(root);
    let path = normalize_mount_path(node_path);
    let rel = if root == "/" {
        path
    } else {
        path.strip_prefix(&root).unwrap_or(&path).to_string()
    };
    let encoded: Vec<String> = rel
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| utf8_percent_encode(segment, PATH_SET).to_string())
        .collect();
    let mut href = format!("{}/{}", base.trim_end_matches('/'), encoded.join("/"));
    if href == base {
        href = format!("{base}/");
    }
    if is_dir && !href.ends_with('/') {
        href.push('/');
    }
    href
}

async fn get_file(
    state: &DavState,
    user: &WebDavUser,
    path: &str,
    headers: &HeaderMap,
    head: bool,
) -> Response {
    let node = match state.vfs.resolve_path(path).await {
        Ok(node) => node,
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::NOT_FOUND, "资源不存在"),
        Err(err) => return error_response(err),
    };
    if node.is_dir {
        return directory_listing(state, user, &node, path).await;
    }
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_range(v, node.size));
    let (status, start, length, content_range) = match range {
        Some(RangeResult::Satisfiable { start, end }) => (
            StatusCode::PARTIAL_CONTENT,
            start,
            end - start + 1,
            Some(format!("bytes {start}-{end}/{}", node.size)),
        ),
        Some(RangeResult::Unsatisfiable) => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{}", node.size)).unwrap(),
            );
            return response;
        }
        None => (StatusCode::OK, 0, node.size, None),
    };
    let etag = format!("\"{}-{}\"", node.inode, node.modified_at);
    if !head {
        let stream = match state.vfs.read_stream(node.inode, start, length).await {
            Ok(stream) => stream,
            Err(err) => return error_response(err),
        };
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
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        if let Some(range) = content_range {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&range).unwrap(),
            );
        }
        headers.insert(
            header::LAST_MODIFIED,
            HeaderValue::from_str(
                &chrono::DateTime::<chrono::Utc>::from(ms_to_system(node.modified_at)).to_rfc2822(),
            )
            .unwrap(),
        );
        response
    } else {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&length.to_string()).unwrap(),
        );
        headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        headers.insert(header::ETAG, HeaderValue::from_str(&etag).unwrap());
        if let Some(range) = content_range {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&range).unwrap(),
            );
        }
        response
    }
}

async fn directory_listing(
    state: &DavState,
    user: &WebDavUser,
    node: &crate::core::vfs::VfsNode,
    path: &str,
) -> Response {
    let children = state.vfs.readdir(node.inode).await.unwrap_or_default();
    let mut html = String::from("<!doctype html><html><head><meta charset=\"utf-8\"><title>");
    html.push_str(&html_escape(&node.name));
    html.push_str("</title><style>body{font-family:system-ui;margin:32px}li{margin:6px 0}</style></head><body><h2>");
    html.push_str(&html_escape(&node.name));
    html.push_str("</h2><ul>");
    for child in children {
        let href = href_for(&user.root_path, &child.path, child.is_dir, &state.base);
        html.push_str("<li><a href=\"");
        html.push_str(&html_escape(&href));
        html.push_str("\">");
        html.push_str(&html_escape(&child.name));
        if child.is_dir {
            html.push('/');
        }
        html.push_str("</a></li>");
    }
    html.push_str("</ul></body></html>");
    let _ = path;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(html))
        .unwrap()
}

async fn put_file(
    state: &DavState,
    user: &WebDavUser,
    path: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "只读用户不能写入");
    }
    if let Some(response) = check_lock(state, path, headers) {
        return response;
    }
    let (parent_path, name) = split_parent(path);
    let parent = match state.vfs.resolve_path(&parent_path).await {
        Ok(node) if node.is_dir => node,
        Ok(_) => return json_error(StatusCode::CONFLICT, "父路径不是目录"),
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::CONFLICT, "父目录不存在"),
        Err(err) => return error_response(err),
    };
    let existed = state.vfs.lookup(parent.inode, &name).await.is_ok();
    let stream = body
        .into_data_stream()
        .map(|chunk| chunk.map_err(|err| std::io::Error::other(err.to_string())));
    let mut reader = StreamReader::new(stream);
    match state
        .vfs
        .put_stream(parent.inode, &name, &mut reader, true, "webdav")
        .await
    {
        Ok(_) => {
            audit_webdav(state, user, "webdav.put", path).await;
            let status = if existed {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::CREATED
            };
            let mut response = Response::new(Body::empty());
            *response.status_mut() = status;
            response
        }
        Err(err) => error_response(err),
    }
}

async fn mkcol(
    state: &DavState,
    user: &WebDavUser,
    path: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "只读用户不能写入");
    }
    if let Some(response) = check_lock(state, path, headers) {
        return response;
    }
    let data = match axum::body::to_bytes(body, 1024).await {
        Ok(data) => data,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "请求体无效"),
    };
    if !data.is_empty() {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "MKCOL 请求体必须为空");
    }
    let (parent_path, name) = split_parent(path);
    let parent = match state.vfs.resolve_path(&parent_path).await {
        Ok(node) if node.is_dir => node,
        Ok(_) => return json_error(StatusCode::CONFLICT, "父路径不是目录"),
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::CONFLICT, "父目录不存在"),
        Err(err) => return error_response(err),
    };
    if state.vfs.lookup(parent.inode, &name).await.is_ok() {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "资源已存在");
    }
    match state
        .vfs
        .mkdir(parent.inode, &name, 0o755, 0, 0, "webdav")
        .await
    {
        Ok(_) => {
            audit_webdav(state, user, "webdav.mkcol", path).await;
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::CREATED;
            response
        }
        Err(err) => error_response(err),
    }
}

async fn delete(state: &DavState, user: &WebDavUser, path: &str, headers: &HeaderMap) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "只读用户不能删除");
    }
    if path == "/" {
        return json_error(StatusCode::FORBIDDEN, "不能删除根目录");
    }
    if let Some(response) = check_lock(state, path, headers) {
        return response;
    }
    match state.vfs.delete_path(path, "webdav").await {
        Ok(()) => {
            audit_webdav(state, user, "webdav.delete", path).await;
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            response
        }
        Err(FluxError::NotFound(_)) => json_error(StatusCode::NOT_FOUND, "资源不存在"),
        Err(err) => error_response(err),
    }
}

async fn move_or_copy(
    state: &DavState,
    user: &WebDavUser,
    src_path: &str,
    headers: &HeaderMap,
    is_move: bool,
) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "只读用户不能修改");
    }
    if let Some(response) = check_lock(state, src_path, headers) {
        return response;
    }
    let destination = match destination_path(&state.base, headers) {
        Some(path) => path,
        None => return json_error(StatusCode::BAD_REQUEST, "缺少或非法的 Destination 头"),
    };
    let dest_path = user_path(&user.root_path, &destination);
    if dest_path == src_path {
        return json_error(StatusCode::FORBIDDEN, "源与目标相同");
    }
    if let Some(response) = check_lock(state, &dest_path, headers) {
        return response;
    }
    let overwrite = headers
        .get("overwrite")
        .and_then(|v| v.to_str().ok())
        .map(|v| !v.eq_ignore_ascii_case("F"))
        .unwrap_or(true);
    let src = match state.vfs.resolve_path(src_path).await {
        Ok(node) => node,
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::NOT_FOUND, "源资源不存在"),
        Err(err) => return error_response(err),
    };
    let (dest_parent_path, dest_name) = split_parent(&dest_path);
    let dest_parent = match state.vfs.resolve_path(&dest_parent_path).await {
        Ok(node) if node.is_dir => node,
        Ok(_) => return json_error(StatusCode::CONFLICT, "目标父路径不是目录"),
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::CONFLICT, "目标父目录不存在"),
        Err(err) => return error_response(err),
    };
    let existing = state.vfs.lookup(dest_parent.inode, &dest_name).await.ok();
    if existing.is_some() && !overwrite {
        return json_error(StatusCode::PRECONDITION_FAILED, "目标已存在");
    }
    let existed = existing.is_some();
    let depth = headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("infinity");
    let result = if is_move {
        if src.mount_id == dest_parent.mount_id {
            state
                .vfs
                .rename(
                    src.parent_inode,
                    &src.name,
                    dest_parent.inode,
                    &dest_name,
                    "webdav",
                )
                .await
        } else {
            let copied = state
                .vfs
                .copy_entry(
                    src.inode,
                    dest_parent.inode,
                    &dest_name,
                    overwrite,
                    None,
                    "webdav",
                )
                .await;
            match copied {
                Ok(node) => {
                    let _ = node;
                    state.vfs.delete_path(src_path, "webdav").await
                }
                Err(err) => Err(err),
            }
        }
    } else if src.is_dir && depth == "0" {
        match state
            .vfs
            .mkdir(
                dest_parent.inode,
                &dest_name,
                src.attr.mode,
                src.attr.uid,
                src.attr.gid,
                "webdav",
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        }
    } else {
        state
            .vfs
            .copy_entry(
                src.inode,
                dest_parent.inode,
                &dest_name,
                overwrite,
                None,
                "webdav",
            )
            .await
            .map(|_| ())
    };
    match result {
        Ok(()) => {
            audit_webdav(
                state,
                user,
                if is_move {
                    "webdav.move"
                } else {
                    "webdav.copy"
                },
                &format!("{src_path} -> {dest_path}"),
            )
            .await;
            let mut response = Response::new(Body::empty());
            *response.status_mut() = if existed {
                StatusCode::NO_CONTENT
            } else {
                StatusCode::CREATED
            };
            response
        }
        Err(err) => error_response(err),
    }
}

fn destination_path(base: &str, headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("destination")?.to_str().ok()?.trim();
    let path = if raw.starts_with("http://") || raw.starts_with("https://") {
        url::Url::parse(raw).ok()?.path().to_string()
    } else {
        raw.split('?').next()?.to_string()
    };
    let decoded = percent_decode_str(&path).decode_utf8_lossy().to_string();
    if decoded == base {
        return Some("/".to_string());
    }
    decoded
        .strip_prefix(&format!("{}/", base))
        .map(|rest| format!("/{}", rest.trim_start_matches('/')))
}

async fn proppatch(
    state: &DavState,
    user: &WebDavUser,
    path: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "WebDAV 用户为只读");
    }
    if let Some(response) = check_lock(state, path, headers) {
        return response;
    }
    let node = match state.vfs.resolve_path(path).await {
        Ok(node) => node,
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::NOT_FOUND, "资源不存在"),
        Err(err) => return error_response(err),
    };
    let data = match axum::body::to_bytes(body, 1024 * 1024).await {
        Ok(data) => data,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "请求体无效"),
    };
    let text = String::from_utf8_lossy(&data);
    let (sets, removes) = parse_proppatch(&text);
    for (name, value) in &sets {
        let _ = sqlx::query(
            "INSERT INTO file_props (inode, name, value) VALUES (?, ?, ?)
             ON CONFLICT(inode, name) DO UPDATE SET value = excluded.value",
        )
        .bind(node.inode)
        .bind(name)
        .bind(value)
        .execute(state.db.pool())
        .await;
    }
    for name in &removes {
        let _ = sqlx::query("DELETE FROM file_props WHERE inode = ? AND name = ?")
            .bind(node.inode)
            .bind(name)
            .execute(state.db.pool())
            .await;
    }
    audit_webdav(state, user, "webdav.proppatch", path).await;
    let mut props = String::new();
    for (name, _) in &sets {
        props.push_str(&format!("<D:{} xmlns:D=\"DAV:\"/>", xml_escape(name)));
    }
    for name in &removes {
        props.push_str(&format!("<D:{} xmlns:D=\"DAV:\"/>", xml_escape(name)));
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>{}</D:href><D:propstat><D:prop>{}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>",
        xml_escape(path),
        props
    );
    xml_response(StatusCode::MULTI_STATUS, xml)
}

fn parse_proppatch(text: &str) -> (Vec<(String, String)>, Vec<String>) {
    use quick_xml::events::Event;
    use quick_xml::Reader;
    let mut reader = Reader::from_str(text);
    let mut sets = Vec::new();
    let mut removes = Vec::new();
    let mut mode = "";
    let mut current: Option<String> = None;
    let mut value = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "set" => mode = "set",
                    "remove" => mode = "remove",
                    "prop" => {}
                    _ if mode == "set" || mode == "remove" => {
                        current = Some(name);
                        value.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if current.is_some() {
                    value.push_str(&xml_unescape(e.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                if name == "set" || name == "remove" {
                    mode = "";
                } else if let Some(current_name) = &current {
                    if *current_name == name {
                        if mode == "set" {
                            sets.push((current_name.clone(), value.clone()));
                        } else if mode == "remove" {
                            removes.push(current_name.clone());
                        }
                        current = None;
                        value.clear();
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (sets, removes)
}

async fn lock(
    state: &DavState,
    user: &WebDavUser,
    path: &str,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "WebDAV 用户为只读");
    }
    let node = match state.vfs.resolve_path(path).await {
        Ok(node) => node,
        Err(FluxError::NotFound(_)) => return json_error(StatusCode::NOT_FOUND, "资源不存在"),
        Err(err) => return error_response(err),
    };
    let timeout = headers
        .get("timeout")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.split(',')
                .find_map(|part| part.trim().strip_prefix("Second-"))
                .and_then(|n| n.parse::<u64>().ok())
        })
        .unwrap_or(state.cfg.webdav.lock_timeout_secs)
        .min(7 * 24 * 3600);
    let data = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&data);
    let owner = extract_owner(&text).unwrap_or_else(|| "flux".to_string());
    let refresh = headers
        .get("if")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            state
                .locks
                .lock()
                .ok()
                .and_then(|locks| {
                    locks
                        .get(path)
                        .map(|lock| lock.username == user.username && v.contains(&lock.token))
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);
    // 已被其他用户/客户端持有的有效锁不能被静默覆盖。
    if !refresh {
        if let Some(existing) = find_lock(state, path) {
            let same_owner = existing.username == user.username;
            if !same_owner {
                return json_error(StatusCode::LOCKED, "资源已被锁定");
            }
        }
    }
    let token = if refresh {
        state
            .locks
            .lock()
            .ok()
            .and_then(|locks| locks.get(path).map(|lock| lock.token.clone()))
            .unwrap_or_else(|| format!("opaquelocktoken:{}", uuid::Uuid::new_v4()))
    } else {
        format!("opaquelocktoken:{}", uuid::Uuid::new_v4())
    };
    let info = LockInfo {
        token: token.clone(),
        owner,
        username: user.username.clone(),
        expires_at: Instant::now() + Duration::from_secs(timeout.max(30)),
        depth_infinity: node.is_dir,
    };
    if let Ok(mut locks) = state.locks.lock() {
        locks.insert(path.to_string(), info.clone());
    }
    audit_webdav(state, user, "webdav.lock", path).await;
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:prop xmlns:D=\"DAV:\"><D:lockdiscovery>{}</D:lockdiscovery></D:prop>",
        active_lock_xml(&info)
    );
    let mut response = xml_response(StatusCode::OK, xml);
    response.headers_mut().insert(
        HeaderName::from_static("lock-token"),
        HeaderValue::from_str(&format!("<{}>", token)).unwrap(),
    );
    response
}

async fn unlock(state: &DavState, user: &WebDavUser, path: &str, headers: &HeaderMap) -> Response {
    if user.read_only || state.cfg.mount.read_only {
        return json_error(StatusCode::FORBIDDEN, "WebDAV 用户为只读");
    }
    let token = headers
        .get("lock-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        });
    let Some(token) = token else {
        return json_error(StatusCode::BAD_REQUEST, "缺少 Lock-Token 头");
    };
    let mut removed = false;
    if let Ok(mut locks) = state.locks.lock() {
        if let Some(info) = locks.get(path) {
            if info.token == token {
                locks.remove(path);
                removed = true;
            }
        }
    }
    if removed {
        audit_webdav(state, user, "webdav.unlock", path).await;
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        response
    } else {
        json_error(StatusCode::CONFLICT, "锁不存在或令牌不匹配")
    }
}

fn find_lock(state: &DavState, path: &str) -> Option<LockInfo> {
    let locks = state.locks.lock().ok()?;
    if let Some(lock) = locks.get(path) {
        if !lock.expired() {
            return Some(lock.clone());
        }
    }
    // 祖先目录的深度锁同样生效。
    let mut current = path.trim_end_matches('/').to_string();
    while let Some(idx) = current.rfind('/') {
        current.truncate(idx);
        if current.is_empty() {
            current.push('/');
        }
        if let Some(lock) = locks.get(&current) {
            if lock.depth_infinity && !lock.expired() {
                return Some(lock.clone());
            }
        }
        if current == "/" {
            break;
        }
    }
    None
}

fn check_lock(state: &DavState, path: &str, headers: &HeaderMap) -> Option<Response> {
    let lock = find_lock(state, path)?;
    let provided = headers
        .get("if")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains(&lock.token))
        .unwrap_or(false);
    if provided {
        None
    } else {
        Some(json_error(StatusCode::LOCKED, "资源已被锁定"))
    }
}

async fn audit_webdav(state: &DavState, user: &WebDavUser, action: &str, detail: &str) {
    let _ = sqlx::query(
        "INSERT INTO audit_log (ts, actor, source, action, target, detail, status)
         VALUES (?, ?, 'webdav', ?, ?, ?, 'ok')",
    )
    .bind(crate::utils::db::now_ms())
    .bind(&user.username)
    .bind(action)
    .bind(action)
    .bind(detail)
    .execute(state.db.pool())
    .await;
}

fn extract_owner(text: &str) -> Option<String> {
    let start = text.find("<D:owner>").or_else(|| text.find("<owner>"))?;
    let tag = if text[start..].starts_with("<D:owner>") {
        ("<D:owner>", "</D:owner>")
    } else {
        ("<owner>", "</owner>")
    };
    let rest = &text[start + tag.0.len()..];
    let end = rest.find(tag.1)?;
    let value = rest[..end].trim().trim_matches(|c| c == '<' || c == '>');
    Some(value.to_string()).filter(|v| !v.is_empty())
}

fn split_parent(path: &str) -> (String, String) {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => ("/".to_string(), trimmed[1..].to_string()),
        Some(idx) => (trimmed[..idx].to_string(), trimmed[idx + 1..].to_string()),
        None => ("/".to_string(), trimmed.to_string()),
    }
}

enum RangeResult {
    Satisfiable { start: u64, end: u64 },
    Unsatisfiable,
}

fn parse_range(value: &str, size: u64) -> Option<RangeResult> {
    let value = value.trim();
    let spec = value.strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end) = if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        if suffix == 0 || size == 0 {
            return Some(RangeResult::Unsatisfiable);
        }
        (size.saturating_sub(suffix), size.saturating_sub(1))
    } else {
        let start: u64 = start.parse().ok()?;
        let end = if end.is_empty() {
            size.saturating_sub(1)
        } else {
            end.parse::<u64>().ok()?.min(size.saturating_sub(1))
        };
        (start, end)
    };
    if size == 0 || start >= size || start > end {
        return Some(RangeResult::Unsatisfiable);
    }
    Some(RangeResult::Satisfiable { start, end })
}

fn xml_response(status: StatusCode, xml: String) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, DAV_XML)
        .body(Body::from(xml))
        .unwrap()
}

fn error_response(err: FluxError) -> Response {
    let status =
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    json_error(status, &err.to_string())
}

fn json_error(status: StatusCode, message: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:error xmlns:D=\"DAV:\"><D:responsedescription>{}</D:responsedescription></D:error>",
        xml_escape(message)
    );
    xml_response(status, body)
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn html_escape(value: &str) -> String {
    xml_escape(value)
}
