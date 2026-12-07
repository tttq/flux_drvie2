//! 内嵌前端静态资源（单二进制部署）。

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "assets/"]
struct Assets;

pub async fn static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    if let Some(asset) = Assets::get(path) {
        return serve(path, asset.data.into_owned());
    }
    // SPA 路由回退；静态资源缺失则返回 404。
    if path.contains('.') && !path.ends_with(".html") {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }
    match Assets::get("index.html") {
        Some(asset) => serve("index.html", asset.data.into_owned()),
        None => (StatusCode::NOT_FOUND, "前端资源未打包").into_response(),
    }
}

fn serve(path: &str, data: Vec<u8>) -> Response {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let mut response = Response::new(Body::from(data));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime.as_ref())
            .unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    // 前端与后端同版本发布：HTML/JS/CSS 禁止长期缓存，避免升级后浏览器继续运行旧版脚本。
    let cache = if path.ends_with(".js") || path.ends_with(".css") || path.ends_with(".html") {
        "no-cache"
    } else {
        "public, max-age=3600"
    };
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    response
}
