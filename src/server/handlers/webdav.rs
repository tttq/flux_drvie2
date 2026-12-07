//! WebDAV 状态与独立用户管理。

use crate::server::middleware::{audit, ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::utils::error::FluxError;
use argon2::password_hash::{rand_core::OsRng, SaltString};
use argon2::{Argon2, PasswordHasher};
use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::sync::atomic::Ordering;

#[derive(Debug, Deserialize)]
pub struct ToggleInput {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct UserInput {
    pub username: Option<String>,
    pub password: Option<String>,
    pub root_path: Option<String>,
    pub read_only: Option<bool>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct LogQuery {
    pub limit: Option<i64>,
}

pub async fn status(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM webdav_users")
        .fetch_one(state.db.pool())
        .await
        .unwrap_or(0);
    ok(json!({
        "enabled": state.webdav_enabled.load(Ordering::Relaxed),
        "path": state.dav_base(),
        "port": state.cfg.webdav_port(),
        "users": users,
        "anonymous": state.cfg.webdav.enable_anonymous,
        "anonymous_read_only": state.cfg.webdav.anonymous_read_only,
        "lock_timeout": state.cfg.webdav.lock_timeout_secs,
        "url": public_webdav_url(&state),
    }))
}

pub async fn toggle(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<ToggleInput>,
) -> ApiResult<Value> {
    state.webdav_enabled.store(input.enabled, Ordering::Relaxed);
    // 同步写入运行时设置，重启后仍保持用户最后一次开关状态。
    let mut stored = crate::server::handlers::setting::load_stored(&state).await;
    if !stored.is_object() {
        stored = json!({});
    }
    if !stored.get("webdav").map(Value::is_object).unwrap_or(false) {
        stored["webdav"] = json!({});
    }
    stored["webdav"]["enabled"] = json!(input.enabled);
    state
        .db
        .set_json_setting(crate::server::handlers::setting::SETTINGS_KEY, &stored)
        .await?;
    audit(
        &state,
        &auth.username,
        "webdav.toggle",
        if input.enabled { "enable" } else { "disable" },
    )
    .await;
    ok(json!({ "enabled": input.enabled }))
}

pub async fn users(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let rows = sqlx::query(
        "SELECT id, username, root_path, read_only, enabled, created_at FROM webdav_users ORDER BY created_at ASC",
    )
    .fetch_all(state.db.pool())
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get::<String, _>("id"),
                "username": row.get::<String, _>("username"),
                "root_path": row.get::<String, _>("root_path"),
                "read_only": row.get::<i64, _>("read_only") != 0,
                "enabled": row.get::<i64, _>("enabled") != 0,
                "created_at": row.get::<i64, _>("created_at"),
            })
        })
        .collect();
    ok(json!({ "items": items }))
}

pub async fn create_user(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<UserInput>,
) -> ApiResult<Value> {
    let username = input
        .username
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| FluxError::Invalid("用户名不能为空".into()))?;
    let password = input
        .password
        .filter(|value| !value.is_empty())
        .ok_or_else(|| FluxError::Invalid("密码不能为空".into()))?;
    let root_path = crate::config::normalize_mount_path(input.root_path.as_deref().unwrap_or("/"));
    let root_node = state.vfs.resolve_path(&root_path).await?;
    if !root_node.is_dir {
        return Err(FluxError::Invalid("WebDAV 根路径必须是目录".into()).into());
    }
    let hash = hash_password(&password)?;
    let id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO webdav_users (id, username, password_hash, root_path, read_only, enabled, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&username)
    .bind(hash)
    .bind(&root_path)
    .bind(if input.read_only.unwrap_or(false) { 1i64 } else { 0 })
    .bind(if input.enabled.unwrap_or(true) { 1i64 } else { 0 })
    .bind(crate::utils::db::now_ms())
    .execute(state.db.pool())
    .await
    .map_err(|err| {
        if err.to_string().contains("UNIQUE") {
            FluxError::AlreadyExists(format!("WebDAV 用户已存在: {username}"))
        } else {
            FluxError::from(err)
        }
    })?;
    audit(
        &state,
        &auth.username,
        "webdav.user.create",
        &format!("{username} root={root_path}"),
    )
    .await;
    ok(json!({ "id": id }))
}

pub async fn update_user(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(input): Json<UserInput>,
) -> ApiResult<Value> {
    let row = sqlx::query(
        "SELECT username, root_path, read_only, enabled FROM webdav_users WHERE id = ?",
    )
    .bind(&id)
    .fetch_optional(state.db.pool())
    .await?
    .ok_or_else(|| FluxError::NotFound("WebDAV 用户不存在".into()))?;
    let username = input
        .username
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| row.get("username"));
    let root_path = input
        .root_path
        .map(|value| crate::config::normalize_mount_path(&value))
        .unwrap_or_else(|| row.get("root_path"));
    let root_node = state.vfs.resolve_path(&root_path).await?;
    if !root_node.is_dir {
        return Err(FluxError::Invalid("WebDAV 根路径必须是目录".into()).into());
    }
    let read_only = input
        .read_only
        .unwrap_or_else(|| row.get::<i64, _>("read_only") != 0);
    let enabled = input
        .enabled
        .unwrap_or_else(|| row.get::<i64, _>("enabled") != 0);
    sqlx::query(
        "UPDATE webdav_users SET username = ?, root_path = ?, read_only = ?, enabled = ? WHERE id = ?",
    )
    .bind(&username)
    .bind(&root_path)
    .bind(if read_only { 1i64 } else { 0 })
    .bind(if enabled { 1i64 } else { 0 })
    .bind(&id)
    .execute(state.db.pool())
    .await?;
    if let Some(password) = input.password.filter(|value| !value.is_empty()) {
        let hash = hash_password(&password)?;
        sqlx::query("UPDATE webdav_users SET password_hash = ? WHERE id = ?")
            .bind(hash)
            .bind(&id)
            .execute(state.db.pool())
            .await?;
    }
    audit(&state, &auth.username, "webdav.user.update", &username).await;
    ok(json!({ "ok": true }))
}

pub async fn delete_user(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    let result = sqlx::query("DELETE FROM webdav_users WHERE id = ?")
        .bind(&id)
        .execute(state.db.pool())
        .await?;
    if result.rows_affected() == 0 {
        return Err(FluxError::NotFound("WebDAV 用户不存在".into()).into());
    }
    audit(&state, &auth.username, "webdav.user.delete", &id).await;
    ok(json!({ "ok": true }))
}

pub async fn logs(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<LogQuery>,
) -> ApiResult<Value> {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let rows = sqlx::query(
        "SELECT id, ts, actor, action, detail FROM audit_log
         WHERE source = 'webdav' OR action LIKE 'webdav%' OR action IN ('login', 'logout')
         ORDER BY id DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(state.db.pool())
    .await?;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let ts: i64 = row.get("ts");
            json!({
                "id": row.get::<i64, _>("id"),
                "time": chrono::DateTime::<chrono::Local>::from(crate::utils::db::ms_to_system(ts))
                    .format("%Y-%m-%d %H:%M:%S").to_string(),
                "actor": row.get::<String, _>("actor"),
                "action": row.get::<String, _>("action"),
                "detail": row.get::<Option<String>, _>("detail"),
            })
        })
        .collect();
    ok(json!({ "items": items }))
}

fn hash_password(password: &str) -> Result<String, FluxError> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|err| FluxError::Internal(format!("生成密码哈希失败: {err}")))
}

fn public_webdav_url(state: &ServerState) -> Option<String> {
    state
        .cfg
        .server
        .public_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|base| format!("{}{}", base.trim_end_matches('/'), state.dav_base()))
}
