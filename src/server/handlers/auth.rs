//! 登录、登出与当前用户。

use crate::server::middleware::{audit, login_response, ApiError, ApiResult};
use crate::server::{ServerState, Session};
use axum::extract::State;
use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, Instant};

#[derive(Debug, Deserialize)]
pub struct LoginInput {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct LoginInfo {
    pub username: String,
    pub role: String,
}

pub async fn login(State(state): State<ServerState>, Json(input): Json<LoginInput>) -> Response {
    let limit = state.cfg.admin.login_rate_limit.max(1);
    {
        let mut attempts = state
            .login_attempts
            .lock()
            .expect("login attempts poisoned");
        let entry = attempts
            .entry(input.username.clone())
            .or_insert((0, Instant::now()));
        if entry.1.elapsed() > Duration::from_secs(300) {
            *entry = (0, Instant::now());
        }
        if entry.0 >= limit {
            return ApiError(crate::utils::error::FluxError::Forbidden(
                "登录尝试过于频繁，请稍后再试".into(),
            ))
            .into_response();
        }
    }
    let admin = &state.cfg.admin;
    let valid =
        input.username == admin.username && verify_password(&admin.password, &input.password);
    if !valid {
        let mut attempts = state
            .login_attempts
            .lock()
            .expect("login attempts poisoned");
        let entry = attempts
            .entry(input.username.clone())
            .or_insert((0, Instant::now()));
        entry.0 += 1;
        return ApiError(crate::utils::error::FluxError::Unauthorized).into_response();
    }
    {
        let mut attempts = state
            .login_attempts
            .lock()
            .expect("login attempts poisoned");
        attempts.remove(&input.username);
    }
    let token = format!(
        "{}{}",
        crate::utils::hash::random_token(),
        crate::utils::hash::random_token()
    );
    let ttl_seconds = state.cfg.admin.session_ttl_hours.max(1) * 3600;
    // 先持久化会话，再返回登录成功；这样服务升级/重启后浏览器仍保持登录。
    if let Err(err) =
        crate::server::persist_session(&state.db, &token, &input.username, ttl_seconds).await
    {
        return ApiError(err).into_response();
    }
    let session = Session {
        username: input.username.clone(),
        expires_at: Instant::now() + Duration::from_secs(ttl_seconds),
    };
    state
        .sessions
        .lock()
        .expect("sessions poisoned")
        .insert(token.clone(), session);
    audit(&state, &input.username, "login", "管理后台登录").await;
    login_response(&token, &input.username, ttl_seconds)
}

pub async fn logout(
    State(state): State<ServerState>,
    auth: crate::server::middleware::AuthUser,
) -> Response {
    state
        .sessions
        .lock()
        .expect("sessions poisoned")
        .remove(&auth.token);
    if let Err(err) = crate::server::remove_session(&state.db, &auth.token).await {
        tracing::warn!("删除持久化会话失败: {err}");
    }
    audit(&state, &auth.username, "logout", "退出登录").await;
    let mut response =
        axum::Json(json!({ "code": 0, "message": "ok", "data": {} })).into_response();
    // 同时清除 HttpOnly Cookie，避免退出后刷新页面又被自动登录。
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static("flux_token=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
    );
    response
}

pub async fn me(auth: crate::server::middleware::AuthUser) -> ApiResult<LoginInfo> {
    crate::server::middleware::ok(LoginInfo {
        username: auth.username,
        role: "admin".into(),
    })
}

fn verify_password(stored: &str, password: &str) -> bool {
    if stored.starts_with("$argon2") {
        use argon2::{Argon2, PasswordHash, PasswordVerifier};
        return PasswordHash::new(stored)
            .map(|hash| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &hash)
                    .is_ok()
            })
            .unwrap_or(false);
    }
    if let Some(plain) = stored.strip_prefix("plain:") {
        return plain == password;
    }
    stored == password
}
