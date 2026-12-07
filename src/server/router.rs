//! 管理 API 路由。

use crate::protocols::webdav_server;
use crate::server::frontend;
use crate::server::ServerState;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use serde_json::json;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

pub fn build(state: ServerState) -> Router {
    let base = state.dav_base();
    let api = api_router();
    let cors_origins = state.cfg.server.cors_origins.clone();
    let admin_enabled = state.cfg.admin.enable;
    let mut router = Router::new();
    if admin_enabled {
        router = router
            .nest("/api", api)
            .fallback(get(frontend::static_handler));
    } else {
        // 显式关闭管理后台时，不暴露 API 与 SPA 登录页，只保留 WebDAV。
        router = router.fallback(any(admin_disabled));
    }
    let router = router
        .route(&base, any(webdav_route))
        .route(&format!("{base}/"), any(webdav_route))
        .route(&format!("{base}/{{*path}}"), any(webdav_route))
        .with_state(state.clone())
        .layer(DefaultBodyLimit::disable())
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(state, security_headers));

    // 未配置跨域来源时保持同源策略；只有明确配置的 origin 才允许携带 Cookie 的跨域请求。
    if cors_origins.is_empty() {
        return router;
    }
    let origins: Vec<HeaderValue> = cors_origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin.trim()).ok())
        .collect();
    if origins.is_empty() {
        return router;
    }
    router.layer(
        CorsLayer::new()
            .allow_origin(origins)
            .allow_credentials(true)
            .allow_methods(Any)
            .allow_headers(Any),
    )
}

async fn security_headers(State(state): State<ServerState>, req: Request, next: Next) -> Response {
    // 授权页需要在 FluxDrive 自己的弹框 iframe 中显示；只对 /auth/ 放开同源 frame，
    // 管理后台其他页面仍保持 frame-ancestors 'none'（或用户配置的白名单）。
    let policy = if req.uri().path().starts_with("/auth/") {
        HeaderValue::from_static("frame-ancestors 'self'")
    } else {
        frame_policy(&state.cfg)
    };
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(header::CONTENT_SECURITY_POLICY, policy);
    response
}

fn frame_policy(cfg: &crate::config::AppConfig) -> HeaderValue {
    let value = if cfg.server.iframe_embedding {
        let sources: Vec<&str> = cfg
            .server
            .frame_ancestors
            .iter()
            .map(|source| source.trim())
            .filter(|source| !source.is_empty())
            .collect();
        if sources.is_empty() {
            "frame-ancestors *".to_string()
        } else {
            format!("frame-ancestors {}", sources.join(" "))
        }
    } else {
        "frame-ancestors 'none'".to_string()
    };
    HeaderValue::from_str(&value)
        .unwrap_or_else(|_| HeaderValue::from_static("frame-ancestors 'none'"))
}

async fn webdav_route(
    State(state): State<ServerState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    webdav_server::dispatch(state.dav.clone(), method, uri, headers, body).await
}

async fn admin_disabled() -> StatusCode {
    StatusCode::NOT_FOUND
}

pub(crate) fn build_admin_only(state: ServerState) -> Router {
    Router::new()
        .nest("/api", api_router())
        .fallback(get(frontend::static_handler))
        .with_state(state.clone())
        .layer(DefaultBodyLimit::disable())
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(state, security_headers))
}

pub(crate) fn build_webdav_only(state: ServerState) -> Router {
    let base = state.dav_base();
    Router::new()
        .route(&base, any(webdav_route))
        .route(&format!("{base}/"), any(webdav_route))
        .route(&format!("{base}/{{*path}}"), any(webdav_route))
        .fallback(any(admin_disabled))
        .with_state(state)
        .layer(DefaultBodyLimit::disable())
}

fn api_router() -> Router<ServerState> {
    use crate::server::handlers::{
        auth, dashboard, files, fnos, mount, oauth, setting, storage, task, webdav,
    };
    Router::new()
        .route("/healthz", get(healthz))
        .route("/auth/login", post(auth::login))
        .route("/auth/logout", post(auth::logout))
        .route("/auth/me", get(auth::me))
        .route("/setup/status", get(setting::setup_status))
        .route("/setup/mount", post(setting::setup_mount))
        .route("/dashboard/overview", get(dashboard::overview))
        .route("/dashboard/bandwidth", get(dashboard::bandwidth))
        .route("/events", get(dashboard::events))
        .route("/events/stream", get(dashboard::events_stream))
        .route("/files", get(files::list))
        .route("/files/stat", get(files::stat))
        .route("/files/search", get(files::search))
        .route("/files/download", get(files::download))
        .route("/files/upload", post(files::upload))
        .route("/files/mkdir", post(files::mkdir))
        .route("/files/rename", post(files::rename))
        .route("/files/delete", post(files::delete))
        .route("/files/copy", post(files::copy))
        .route("/files/move", post(files::move_entry))
        .route("/storages", get(storage::list).post(storage::create))
        .route("/storages/providers", get(storage::providers))
        .route("/storages/fnos/mounts", get(fnos::mounts))
        .route("/storages/115/qrcode", post(storage::pan115_qrcode))
        .route(
            "/storages/115/qrcode/poll",
            post(storage::pan115_qrcode_poll),
        )
        .route("/storages/test", post(storage::test))
        .route("/storages/browse", get(storage::browse))
        .route("/storages/folders", post(storage::cloud_folders))
        .route("/storages/oauth/start", post(oauth::start))
        .route("/storages/oauth/result", get(oauth::result))
        .route("/storages/oauth/complete", post(oauth::complete))
        .route("/storages/oauth/115/complete", post(oauth::complete_115))
        .route(
            "/storages/{id}",
            get(storage::get_one)
                .put(storage::update)
                .delete(storage::remove),
        )
        .route("/storages/{id}/toggle", post(storage::toggle))
        .route("/storages/{id}/refresh", post(storage::refresh))
        .route("/storages/{id}/quota", get(storage::quota))
        .route("/mounts", get(mount::list))
        .route("/mounts/status", get(mount::list))
        .route(
            "/mounts/fuse",
            post(mount::start_fuse).delete(mount::stop_fuse),
        )
        .route("/tasks", get(task::list).post(task::create))
        .route("/tasks/finished", delete(task::clear_finished))
        .route("/tasks/{id}", get(task::get_one).delete(task::remove))
        .route("/tasks/{id}/pause", post(task::pause))
        .route("/tasks/{id}/resume", post(task::resume))
        .route("/tasks/{id}/cancel", post(task::cancel))
        .route("/webdav/status", get(webdav::status))
        .route("/webdav/toggle", post(webdav::toggle))
        .route(
            "/webdav/users",
            get(webdav::users).post(webdav::create_user),
        )
        .route(
            "/webdav/users/{id}",
            put(webdav::update_user).delete(webdav::delete_user),
        )
        .route("/webdav/logs", get(webdav::logs))
        .route(
            "/settings",
            get(setting::get_settings).put(setting::update_settings),
        )
        .route("/settings/system", get(setting::system))
        .route("/settings/cache/clear", post(setting::clear_cache))
        .fallback(api_not_found)
        .layer(DefaultBodyLimit::disable())
}

async fn api_not_found() -> Response {
    let body = Json(json!({
        "code": 404,
        "message": "接口不存在",
        "data": null,
    }));
    (StatusCode::NOT_FOUND, body).into_response()
}

/// 无需登录的存活探针：初始化向导用它判断正式服务是否已经接管端口。
async fn healthz() -> Json<serde_json::Value> {
    Json(json!({
        "code": 0,
        "message": "ok",
        "data": { "version": env!("CARGO_PKG_VERSION") },
    }))
}

#[cfg(test)]
mod tests {
    use super::frame_policy;
    use crate::config::AppConfig;

    #[test]
    fn frame_policy_defaults_to_deny() {
        let cfg = AppConfig::default();
        assert_eq!(
            frame_policy(&cfg).to_str().unwrap(),
            "frame-ancestors 'none'"
        );
    }

    #[test]
    fn frame_policy_allows_configured_origins() {
        let mut cfg = AppConfig::default();
        cfg.server.iframe_embedding = true;
        assert_eq!(frame_policy(&cfg).to_str().unwrap(), "frame-ancestors *");
        cfg.server.frame_ancestors = vec!["https://nas.example.com".into()];
        assert_eq!(
            frame_policy(&cfg).to_str().unwrap(),
            "frame-ancestors https://nas.example.com"
        );
    }
}
