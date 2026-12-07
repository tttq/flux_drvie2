//! 云盘管理 API。

use crate::server::middleware::{audit, ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::storage::manager::StorageManager;
use crate::utils::error::FluxError;
use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::time::Duration;

const MASK: &str = "••••••";

#[derive(Debug, Deserialize, Default)]
pub struct StorageInput {
    pub name: Option<String>,
    pub provider: Option<String>,
    pub mount_path: Option<String>,
    pub root_path: Option<String>,
    pub cache_enabled: Option<bool>,
    pub encrypt_enabled: Option<bool>,
    pub enabled: Option<bool>,
    #[serde(default)]
    pub config: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
pub struct TestInput {
    pub provider: String,
    #[serde(default)]
    pub config: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
pub struct ToggleInput {
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    #[serde(default = "root")]
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct CloudBrowseInput {
    pub provider: String,
    pub path: Option<String>,
    pub storage_id: Option<String>,
    #[serde(default)]
    pub config: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
pub struct Pan115QrStart {
    #[serde(default)]
    pub client_id: String,
}

#[derive(Debug, Deserialize)]
pub struct Pan115QrPoll {
    pub uid: String,
    pub time: i64,
    pub sign: String,
    pub code_verifier: String,
}

fn root() -> String {
    "/".into()
}

fn validate_root_path(path: &str) -> Result<(), FluxError> {
    if !path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return Err(FluxError::Invalid(
            "云盘根目录必须是云盘内的绝对路径，且不能包含 ..".into(),
        ));
    }
    Ok(())
}

pub async fn list(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let records = state.storages.list();
    let futures = records.into_iter().map(|record| {
        let storages = state.storages.clone();
        let ttl = state.cfg.cache.quota_ttl_secs;
        async move {
            let quota = tokio::time::timeout(
                Duration::from_secs(4),
                storages.quota_cached(&record.id, ttl),
            )
            .await
            .ok()
            .and_then(|result| result.ok());
            json!({
                "id": record.id,
                "name": record.name,
                "provider": record.provider,
                "mount_path": record.mount_path,
                "root_path": record.root_path,
                "cache_enabled": record.cache_enabled,
                "encrypt_enabled": record.encrypt_enabled,
                "enabled": record.enabled,
                "created_at": record.created_at,
                "updated_at": record.updated_at,
                "last_error": record.last_error,
                "last_sync_at": record.last_sync_at,
                "quota": quota.map(|q| json!({
                    "total": q.total,
                    "used": q.used,
                    "free": q.free(),
                    "usage": if q.total > 0 { q.used as f64 / q.total as f64 * 100.0 } else { 0.0 },
                })),
            })
        }
    });
    let items: Vec<Value> = futures::future::join_all(futures).await;
    ok(json!({ "items": items }))
}

pub async fn providers(_auth: AuthUser) -> ApiResult<Value> {
    let catalog = StorageManager::catalog();
    ok(json!({ "providers": catalog }))
}

pub async fn get_one(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    let record = state
        .storages
        .record(&id)
        .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
    let config = state
        .storages
        .config(&id)
        .map(|value| mask_config(&value))
        .unwrap_or_else(|| json!({}));
    ok(json!({ "storage": record, "config": config }))
}

pub async fn create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<StorageInput>,
) -> ApiResult<Value> {
    let name = input
        .name
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| FluxError::Invalid("云盘名称不能为空".into()))?;
    let provider = input
        .provider
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| FluxError::Invalid("请选择云盘类型".into()))?;
    let explicit_mount = input
        .mount_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(crate::config::normalize_mount_path);
    let base_mount = explicit_mount
        .clone()
        .unwrap_or_else(|| format!("/{}", crate::config::slug(&name)));
    let mount_path = if explicit_mount.is_some() {
        base_mount
    } else {
        state
            .storages
            .next_available_mount_path(&state.db, &base_mount, None)
            .await?
    };
    if mount_path == "/" {
        return Err(FluxError::Invalid("挂载路径不能是根目录 /".into()).into());
    }
    let root_path = input
        .root_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(crate::config::normalize_mount_path)
        .unwrap_or_else(|| "/".into());
    validate_root_path(&root_path)?;
    let cache_enabled = input.cache_enabled.unwrap_or(true);
    let encrypt_enabled = input
        .encrypt_enabled
        .unwrap_or_else(|| state.vfs.security_enabled());
    let enabled = input.enabled.unwrap_or(true);
    let config = Value::Object(input.config);
    let record = state
        .storages
        .add(
            &state.db,
            &name,
            &provider,
            &mount_path,
            &root_path,
            cache_enabled,
            encrypt_enabled,
            config,
            enabled,
        )
        .await?;
    if enabled {
        if let Err(err) = state.vfs.sync_storage(&record).await {
            let _ = state.storages.remove(&state.db, &record.id).await;
            state.vfs.remove_storage_tree(&record.id).await.ok();
            return Err(err.into());
        }
    }
    audit(
        &state,
        &auth.username,
        "storage.create",
        &format!("{name} ({provider}) -> {mount_path}"),
    )
    .await;
    ok(json!(record))
}

pub async fn update(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(input): Json<StorageInput>,
) -> ApiResult<Value> {
    let existing = state
        .storages
        .record(&id)
        .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
    let name = input
        .name
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(existing.name.clone());
    let provider = input
        .provider
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(existing.provider.clone());
    let mount_path = input
        .mount_path
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(existing.mount_path.clone());
    if crate::config::normalize_mount_path(&mount_path) == "/" {
        return Err(FluxError::Invalid("挂载路径不能是根目录 /".into()).into());
    }
    let root_path = input
        .root_path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(crate::config::normalize_mount_path)
        .unwrap_or_else(|| existing.root_path.clone());
    validate_root_path(&root_path)?;
    let cache_enabled = input.cache_enabled.unwrap_or(existing.cache_enabled);
    let encrypt_enabled = input.encrypt_enabled.unwrap_or(existing.encrypt_enabled);
    let enabled = input.enabled.unwrap_or(existing.enabled);
    let merged = merge_config(
        state.storages.config(&id).unwrap_or_else(|| json!({})),
        input.config,
    );
    let record = state
        .storages
        .update(
            &state.db,
            &id,
            &name,
            &provider,
            &mount_path,
            &root_path,
            cache_enabled,
            encrypt_enabled,
            merged,
            enabled,
        )
        .await?;
    let mount_changed = crate::config::normalize_mount_path(&existing.mount_path)
        != crate::config::normalize_mount_path(&record.mount_path);
    let root_changed = crate::config::normalize_mount_path(&existing.root_path)
        != crate::config::normalize_mount_path(&record.root_path);
    let provider_changed = existing.provider != record.provider;
    let enabled_changed = existing.enabled != record.enabled;
    let encrypt_changed = existing.encrypt_enabled != record.encrypt_enabled;
    if mount_changed
        || root_changed
        || provider_changed
        || enabled_changed
        || encrypt_changed
        || !record.enabled
    {
        state.vfs.remove_storage_tree(&id).await?;
        if record.enabled {
            state.vfs.sync_storage(&record).await?;
        }
    } else {
        // 仅更新名称或凭证时保留现有 inode 与 POSIX 属性，只做一次目录对账。
        state.vfs.sync_storage(&record).await?;
    }
    audit(
        &state,
        &auth.username,
        "storage.update",
        &format!("{} ({})", record.name, record.provider),
    )
    .await;
    ok(json!(record))
}

pub async fn remove(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    let record = state
        .storages
        .record(&id)
        .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
    state.vfs.remove_storage_tree(&id).await?;
    state.storages.remove(&state.db, &id).await?;
    audit(
        &state,
        &auth.username,
        "storage.delete",
        &format!("{}({})", record.name, id),
    )
    .await;
    ok(json!({ "ok": true }))
}

pub async fn toggle(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(input): Json<ToggleInput>,
) -> ApiResult<Value> {
    let record = state
        .storages
        .set_enabled(&state.db, &id, input.enabled)
        .await?;
    if record.enabled {
        state.vfs.sync_storage(&record).await?;
    } else {
        state.vfs.remove_storage_tree(&id).await?;
    }
    audit(
        &state,
        &auth.username,
        "storage.toggle",
        &format!("{} enabled={}", record.name, record.enabled),
    )
    .await;
    ok(json!(record))
}

pub async fn refresh(
    State(state): State<ServerState>,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    let provider = state
        .storages
        .get_provider(&id)
        .ok_or_else(|| FluxError::NotFound(format!("云盘未启用: {id}")))?;
    provider.refresh_auth().await?;
    state.storages.persist_credentials(&state.db, &id).await?;
    let record = state
        .storages
        .record(&id)
        .ok_or_else(|| FluxError::NotFound(format!("云盘不存在: {id}")))?;
    state.vfs.sync_storage(&record).await?;
    state.vfs.clear_cache().await;
    audit(&state, &auth.username, "storage.refresh", &record.name).await;
    ok(json!({ "ok": true }))
}

pub async fn quota(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    let quota = state.storages.quota_cached(&id, 0).await?;
    ok(json!({
        "total": quota.total,
        "used": quota.used,
        "free": quota.free(),
        "usage": if quota.total > 0 { quota.used as f64 / quota.total as f64 * 100.0 } else { 0.0 },
    }))
}

pub async fn pan115_qrcode(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Json(input): Json<Pan115QrStart>,
) -> ApiResult<Value> {
    let client_id = if input.client_id.trim().is_empty() {
        crate::storage::builtin_apps::pan115_device_app_id()
    } else {
        input.client_id.trim().to_string()
    };
    if !(4..=32).contains(&client_id.len()) || !client_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(FluxError::Invalid("115 授权 AppID 配置无效".into()).into());
    }
    let data = crate::storage::pan115_auth::start(state.storages.http(), &client_id).await?;
    ok(data)
}

pub async fn pan115_qrcode_poll(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Json(input): Json<Pan115QrPoll>,
) -> ApiResult<Value> {
    let data = crate::storage::pan115_auth::poll(
        state.storages.http(),
        &input.uid,
        input.time,
        &input.sign,
        &input.code_verifier,
    )
    .await?;
    ok(data)
}

pub async fn test(_auth: AuthUser, Json(input): Json<TestInput>) -> ApiResult<Value> {
    let http =
        crate::utils::http_client::HttpClient::new(&crate::config::PerformanceConfig::default(), 0)
            .map_err(FluxError::from)?;
    let (meta, quota) =
        StorageManager::test_connection(&input.provider, &Value::Object(input.config), http)
            .await?;
    ok(json!({
        "name": meta.name,
        "is_dir": meta.is_dir,
        "quota": quota.map(|q| json!({ "total": q.total, "used": q.used, "free": q.free() })),
    }))
}

pub async fn browse(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<BrowseQuery>,
) -> ApiResult<Value> {
    let node = state.vfs.resolve_path(&query.path).await?;
    if !node.is_dir {
        return Err(FluxError::Invalid("目标不是目录".into()).into());
    }
    let entries = state.vfs.readdir(node.inode).await?;
    let mut breadcrumbs = Vec::new();
    let mut current = String::new();
    for segment in query
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
    {
        current.push('/');
        current.push_str(segment);
        breadcrumbs.push(json!({ "name": segment, "path": current }));
    }
    ok(json!({
        "path": query.path,
        "node": node,
        "entries": entries,
        "breadcrumbs": breadcrumbs,
    }))
}

pub async fn cloud_folders(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Json(input): Json<CloudBrowseInput>,
) -> ApiResult<Value> {
    let mut config = input
        .storage_id
        .as_deref()
        .and_then(|id| state.storages.config(id))
        .unwrap_or_else(|| json!({}));
    config = merge_config(config, input.config);
    let provider = StorageManager::build_provider(
        "__cloud_browse__",
        &input.provider,
        &config,
        state.storages.http().clone(),
    )?;
    provider.refresh_auth().await?;
    let path = crate::config::normalize_mount_path(input.path.as_deref().unwrap_or("/"));
    let current_id = StorageManager::resolve_root_file_id(provider.as_ref(), &path).await?;
    let entries = provider.list_dir(&current_id).await?;
    let dirs: Vec<Value> = entries
        .into_iter()
        .filter(|entry| entry.is_dir)
        .map(|entry| {
            let child_path = if path == "/" {
                format!("/{}", entry.name)
            } else {
                format!("{}/{}", path.trim_end_matches('/'), entry.name)
            };
            json!({ "name": entry.name, "path": child_path })
        })
        .collect();
    ok(json!({ "path": path, "entries": dirs }))
}

fn mask_config(value: &Value) -> Value {
    let Value::Object(map) = value else {
        return value.clone();
    };
    let mut masked = Map::new();
    for (key, value) in map {
        let lower = key.to_lowercase();
        let secret = lower.contains("token")
            || lower.contains("password")
            || lower.contains("secret")
            || lower.contains("cookie");
        if secret && value.as_str().map(|s| !s.is_empty()).unwrap_or(false) {
            masked.insert(key.clone(), Value::String(MASK.into()));
        } else {
            masked.insert(key.clone(), value.clone());
        }
    }
    Value::Object(masked)
}

fn merge_config(existing: Value, input: Map<String, Value>) -> Value {
    let mut merged = match existing {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    for (key, value) in input {
        if value.is_null() {
            continue;
        }
        if value.as_str() == Some(MASK) {
            continue;
        }
        if value.as_str() == Some("") {
            continue;
        }
        merged.insert(key, value);
    }
    Value::Object(merged)
}
