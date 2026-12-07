//! 管理 API 的鉴权、统一响应与审计辅助。

use crate::server::ServerState;
use crate::utils::error::{FluxError, StorageError};
use axum::extract::FromRequestParts;
use axum::http::{header, request::Parts, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use serde_json::json;

#[derive(Debug, Clone, Serialize)]
pub struct ApiResponse<T> {
    pub code: i32,
    pub message: String,
    pub data: T,
}

pub type ApiResult<T> = std::result::Result<Json<ApiResponse<T>>, ApiError>;

pub fn ok<T: Serialize>(data: T) -> ApiResult<T> {
    Ok(Json(ApiResponse {
        code: 0,
        message: "ok".into(),
        data,
    }))
}

#[derive(Debug)]
pub struct ApiError(pub FluxError);

impl From<FluxError> for ApiError {
    fn from(err: FluxError) -> Self {
        Self(err)
    }
}

impl From<StorageError> for ApiError {
    fn from(err: StorageError) -> Self {
        Self(FluxError::from(err))
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        Self(FluxError::from(err))
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        Self(FluxError::Io(err))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status =
            StatusCode::from_u16(self.0.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = Json(json!({
            "code": self.0.status_code(),
            "message": self.0.to_string(),
            "data": null,
        }));
        (status, body).into_response()
    }
}

pub struct AuthUser {
    pub username: String,
    pub token: String,
}

impl FromRequestParts<ServerState> for AuthUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &ServerState,
    ) -> std::result::Result<Self, Self::Rejection> {
        let token = token_from(parts).ok_or_else(unauthorized)?;
        let mut sessions = state.sessions.lock().expect("sessions poisoned");
        match sessions.get(&token) {
            Some(session) if session.expires_at > std::time::Instant::now() => Ok(Self {
                username: session.username.clone(),
                token,
            }),
            Some(_) => {
                sessions.remove(&token);
                Err(unauthorized())
            }
            None => Err(unauthorized()),
        }
    }
}

fn token_from(parts: &Parts) -> Option<String> {
    if let Some(value) = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
        {
            let token = token.trim();
            if !token.is_empty() {
                return Some(token.to_string());
            }
        }
    }
    let cookie = parts
        .headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())?;
    for part in cookie.split(';') {
        if let Some(value) = part.trim().strip_prefix("flux_token=") {
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn unauthorized() -> Response {
    let body = Json(json!({
        "code": 401,
        "message": "尚未登录或登录已过期",
        "data": null,
    }));
    let mut response = (StatusCode::UNAUTHORIZED, body).into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"FluxDrive\""),
    );
    response
}

/// 生成带 Cookie 的登录响应。
pub fn login_response(token: &str, username: &str, ttl_seconds: u64) -> Response {
    let body = Json(json!({
        "code": 0,
        "message": "ok",
        "data": {
            "token": token,
            "username": username,
            "expires_in": ttl_seconds,
        }
    }));
    let mut response = body.into_response();
    let cookie =
        format!("flux_token={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={ttl_seconds}");
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

pub async fn audit(state: &ServerState, actor: &str, action: &str, detail: &str) {
    let _ = sqlx::query(
        "INSERT INTO audit_log (ts, actor, source, action, target, detail, status)
         VALUES (?, ?, 'api', ?, ?, ?, 'ok')",
    )
    .bind(crate::utils::db::now_ms())
    .bind(actor)
    .bind(action)
    .bind(action)
    .bind(detail)
    .execute(state.db.pool())
    .await;
}
