//! 系统设置：缓存、并发、分块、日志与 WebDAV 运行时开关。

use crate::core::io_scheduler::IoConfig;
use crate::server::middleware::{audit, ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::utils::error::FluxError;
use axum::extract::State;
use axum::Json;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::Ordering;

pub(crate) const SETTINGS_KEY: &str = "runtime.settings";

pub async fn get_settings(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let stored = load_stored(&state).await;
    let mount_configured = mount_configured_from(&stored, &state.cfg);
    let mount_path = if mount_configured {
        mount_path_from(&stored, &state)
    } else {
        suggested_mount_path(&state)
    };
    let io = state.vfs.io().config();
    let cache_ttl = state.vfs.cache().ttl();
    let cache_cfg = stored.get("cache").cloned().unwrap_or_else(|| json!({}));
    let perf = stored
        .get("performance")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let logging = stored.get("logging").cloned().unwrap_or_else(|| json!({}));
    let security = stored.get("security").cloned().unwrap_or_else(|| json!({}));
    let tasks = stored.get("tasks").cloned().unwrap_or_else(|| json!({}));
    ok(json!({
        "server": {
            "listen": state.cfg.server.listen,
            "port": state.cfg.server.port,
            "data_dir": state.cfg.data_dir().to_string_lossy(),
            "temp_dir": state.cfg.temp_dir().to_string_lossy(),
            "public_url": state.cfg.server.public_url,
        },
        "cache": {
            "meta_cache_size": state.cfg.cache.meta_cache_size,
            "meta_cache_ttl": cache_ttl,
            "dir_preload": cache_cfg.get("dir_preload").and_then(Value::as_bool).unwrap_or(state.cfg.cache.dir_preload),
            "preload_depth": cache_cfg.get("preload_depth").and_then(Value::as_u64).unwrap_or(state.cfg.cache.preload_depth as u64),
            "quota_ttl_secs": state.cfg.cache.quota_ttl_secs,
            "event_retention": state.cfg.cache.event_retention,
            "enabled": state.vfs.cache().is_enabled(),
        },
        "performance": {
            "default_chunk_size": perf.get("default_chunk_size").and_then(Value::as_u64).unwrap_or(io.default_chunk_size),
            "min_chunk_size": perf.get("min_chunk_size").and_then(Value::as_u64).unwrap_or(io.min_chunk_size),
            "max_chunk_size": perf.get("max_chunk_size").and_then(Value::as_u64).unwrap_or(io.max_chunk_size),
            "max_concurrent_per_storage": perf.get("max_concurrent_per_storage").and_then(Value::as_u64).unwrap_or(io.max_concurrent as u64),
            "max_buffer_memory_mb": state.vfs.memory_limit() / 1024 / 1024,
            "enable_readahead": perf.get("enable_readahead").and_then(Value::as_bool).unwrap_or(io.enable_readahead),
            "readahead_chunks": io.readahead_chunks,
            "max_retries": state.storages.http().max_retries(),
            "rate_limit_per_sec": state.cfg.performance.rate_limit_per_sec,
            "stream_buffer_kb": io.stream_buffer / 1024,
        },
        "logging": {
            "level": logging.get("level").and_then(Value::as_str).unwrap_or(&state.cfg.logging.level),
            "format": state.cfg.logging.format,
            "file": state.cfg.logging.file,
        },
        "security": {
            "enabled": state.vfs.security_enabled(),
            "encrypted": state.vfs.crypto().is_some(),
            "encrypted_paths": security.get("encrypted_paths").cloned().unwrap_or_else(|| json!(state.cfg.security.encrypted_paths)),
        },
        "tasks": {
            "max_concurrent": tasks.get("max_concurrent").and_then(Value::as_u64).unwrap_or(state.cfg.tasks.max_concurrent as u64),
            "checkpoint_interval_secs": state.cfg.tasks.checkpoint_interval_secs,
            "keep_finished": state.cfg.tasks.keep_finished,
        },
        "webdav": {
            "enabled": state.webdav_enabled.load(Ordering::Relaxed),
            "path": state.dav_base(),
            "enable_anonymous": state.cfg.webdav.enable_anonymous,
            "anonymous_read_only": state.cfg.webdav.anonymous_read_only,
            "lock_timeout_secs": state.cfg.webdav.lock_timeout_secs,
        },
        "mount": {
            "path": mount_path,
            "configured": mount_configured,
            "suggested_path": suggested_mount_path(&state),
            "allow_other": state.cfg.mount.allow_other,
            "read_only": state.cfg.mount.read_only,
            "auto_mount": state.cfg.mount.auto_mount,
        },
        "restart_required": [],
    }))
}

pub async fn update_settings(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(patch): Json<Value>,
) -> ApiResult<Value> {
    if !patch.is_object() {
        return Err(FluxError::Invalid("设置必须是 JSON 对象".into()).into());
    }
    validate(&patch)?;
    let mut stored = load_stored(&state).await;
    deep_merge(&mut stored, &patch);
    state.db.set_json_setting(SETTINGS_KEY, &stored).await?;
    apply_runtime(&state, &stored).await?;
    audit(
        &state,
        &auth.username,
        "settings.update",
        &patch.to_string(),
    )
    .await;
    get_settings(State(state), auth).await
}

pub async fn system(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let db_size = std::fs::metadata(state.cfg.db_path())
        .map(|meta| meta.len())
        .unwrap_or(0);
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "flux-drive".into());
    ok(json!({
        "version": crate::VERSION,
        "rust_version": env!("CARGO_PKG_RUST_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "hostname": hostname,
        "pid": std::process::id(),
        "uptime": state.started_at.elapsed().as_secs(),
        "data_dir": state.cfg.data_dir().to_string_lossy(),
        "db_path": state.cfg.db_path().to_string_lossy(),
        "db_size": db_size,
        "temp_dir": state.cfg.temp_dir().to_string_lossy(),
        "nodes": state.vfs.count_nodes().await,
        "memory_used": state.vfs.memory_used().await,
        "memory_limit": state.vfs.memory_limit(),
        "fuse_supported": crate::protocols::fuse::supported(),
        "webdav": {
            "enabled": state.webdav_enabled.load(Ordering::Relaxed),
            "path": state.dav_base(),
        },
    }))
}

pub async fn clear_cache(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    state.vfs.clear_cache().await;
    ok(json!({ "ok": true }))
}

#[derive(Debug, serde::Deserialize)]
pub struct SetupMountInput {
    pub path: String,
}

pub async fn setup_status(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let stored = load_stored(&state).await;
    let configured = mount_configured_from(&stored, &state.cfg);
    let suggested = suggested_mount_path(&state);
    let fuse_reason = crate::protocols::fuse::unavailable_reason();
    ok(json!({
        "mount_configured": configured,
        "mount_path": if configured { mount_path_from(&stored, &state) } else { suggested.clone() },
        "suggested_mount_path": suggested,
        "fuse_supported": crate::protocols::fuse::supported(),
        "fuse_available": crate::protocols::fuse::supported() && fuse_reason.is_none(),
        "fuse_reason": fuse_reason,
        "encryption_enabled": state.vfs.security_enabled(),
        "webdav_enabled": state.webdav_enabled.load(Ordering::Relaxed),
    }))
}

pub async fn setup_mount(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<SetupMountInput>,
) -> ApiResult<Value> {
    let raw = input.path.trim().to_string();
    if raw.is_empty() {
        return Err(FluxError::Invalid("默认挂载点不能为空".into()).into());
    }
    let path = std::path::PathBuf::from(&raw);
    if !path.is_absolute() {
        return Err(FluxError::Invalid("默认挂载点必须是绝对路径".into()).into());
    }
    if path.parent().is_none() {
        return Err(FluxError::Invalid("不能直接挂载到文件系统根目录".into()).into());
    }
    tokio::fs::create_dir_all(&path).await.map_err(|err| {
        FluxError::Config(format!("无法创建默认挂载点 {}: {err}", path.display()))
    })?;
    let mut stored = load_stored(&state).await;
    if !stored.is_object() {
        stored = json!({});
    }
    if !stored.get("mount").map(Value::is_object).unwrap_or(false) {
        stored["mount"] = json!({});
    }
    stored["mount"]["path"] = json!(raw);
    stored["mount"]["configured"] = json!(true);
    state.db.set_json_setting(SETTINGS_KEY, &stored).await?;
    audit(&state, &auth.username, "mount.setup", &raw).await;
    ok(json!({
        "mount_configured": true,
        "mount_path": raw,
    }))
}

pub(crate) fn mount_path_from(settings: &Value, state: &ServerState) -> String {
    settings
        .get("mount")
        .and_then(|mount| mount.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(&state.cfg.mount.path)
        .to_string()
}

pub(crate) fn mount_configured_from(settings: &Value, cfg: &crate::config::AppConfig) -> bool {
    if settings
        .get("mount")
        .and_then(|mount| mount.get("configured"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    // 兼容 v0.1.7 及更早版本：初始化向导只写了 config.toml 的挂载点和管理员账号，
    // 没有写数据库里的 mount.configured。管理员已不是默认值且挂载点是绝对路径时，
    // 视为已经完成挂载初始化，避免继续弹“配置挂载点”并跳过自动挂载。
    let admin_ready = !cfg.admin.username.trim().is_empty()
        && !cfg.admin.password.is_empty()
        && cfg.admin.password != "admin";
    let mount_path = cfg.mount.path.trim();
    admin_ready && !mount_path.is_empty() && Path::new(mount_path).is_absolute()
}

/// 给首次配置的推荐路径：保证是当前平台的绝对路径。
///
/// 配置默认值 `/CloudNAS` 只适用于 Unix；Windows 的 `/CloudNAS` 不是绝对路径，
/// 因此回退到数据目录下的 `CloudNAS`。
pub(crate) fn suggested_mount_path(state: &ServerState) -> String {
    let configured = std::path::PathBuf::from(&state.cfg.mount.path);
    if configured.is_absolute() {
        return configured.to_string_lossy().to_string();
    }
    let data_dir = state.cfg.data_dir();
    let absolute_data = if data_dir.is_absolute() {
        data_dir
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(data_dir)
    };
    absolute_data.join("CloudNAS").to_string_lossy().to_string()
}

pub(crate) async fn apply_runtime(state: &ServerState, settings: &Value) -> Result<(), FluxError> {
    if let Some(cache) = settings.get("cache") {
        if let Some(ttl) = cache.get("meta_cache_ttl").and_then(Value::as_u64) {
            state.vfs.cache().set_ttl(ttl);
        }
        if let Some(enabled) = cache.get("enabled").and_then(Value::as_bool) {
            state.vfs.cache().set_enabled(enabled);
        }
        let preload = cache
            .get("dir_preload")
            .and_then(Value::as_bool)
            .unwrap_or(state.cfg.cache.dir_preload);
        let depth = cache
            .get("preload_depth")
            .and_then(Value::as_u64)
            .unwrap_or(state.cfg.cache.preload_depth as u64) as u32;
        state.vfs.set_preload(preload, depth);
    }
    if let Some(perf) = settings.get("performance") {
        let mut cfg: IoConfig = state.vfs.io().config();
        let mut changed = false;
        if let Some(value) = perf.get("default_chunk_size").and_then(Value::as_u64) {
            cfg.default_chunk_size = value;
            changed = true;
        }
        if let Some(value) = perf.get("min_chunk_size").and_then(Value::as_u64) {
            cfg.min_chunk_size = value;
            changed = true;
        }
        if let Some(value) = perf.get("max_chunk_size").and_then(Value::as_u64) {
            cfg.max_chunk_size = value;
            changed = true;
        }
        if let Some(value) = perf
            .get("max_concurrent_per_storage")
            .and_then(Value::as_u64)
        {
            cfg.max_concurrent = value as u32;
            changed = true;
        }
        if let Some(value) = perf.get("max_buffer_memory_mb").and_then(Value::as_u64) {
            cfg.max_buffer_bytes = value * 1024 * 1024;
            state.vfs.set_memory_limit(cfg.max_buffer_bytes);
            changed = true;
        }
        if let Some(value) = perf.get("enable_readahead").and_then(Value::as_bool) {
            cfg.enable_readahead = value;
            changed = true;
        }
        if let Some(value) = perf.get("readahead_chunks").and_then(Value::as_u64) {
            cfg.readahead_chunks = value as u32;
            changed = true;
        }
        if let Some(value) = perf.get("stream_buffer_kb").and_then(Value::as_u64) {
            cfg.stream_buffer = (value.max(64) * 1024) as usize;
            changed = true;
        }
        if changed {
            state.vfs.io().set_config(cfg);
        }
        if let Some(retries) = perf.get("max_retries").and_then(Value::as_u64) {
            let retries = retries.min(50) as u32;
            let mut policy =
                crate::utils::http_client::RetryPolicy::from_config(&state.cfg.performance);
            policy.max_retries = retries;
            state.vfs.io().set_retry_policy(policy);
            state.storages.http().set_max_retries(retries);
        }
    }
    if let Some(webdav) = settings.get("webdav") {
        if let Some(enabled) = webdav.get("enabled").and_then(Value::as_bool) {
            state.webdav_enabled.store(enabled, Ordering::Relaxed);
        }
    }
    if let Some(security) = settings.get("security") {
        if let Some(enabled) = security.get("enabled").and_then(Value::as_bool) {
            state.vfs.set_security_enabled(enabled);
        }
    }
    Ok(())
}

pub(crate) async fn load_stored(state: &ServerState) -> Value {
    state
        .db
        .get_json_setting::<Value>(SETTINGS_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}))
}

fn validate(patch: &Value) -> Result<(), FluxError> {
    if let Some(perf) = patch.get("performance") {
        for key in ["default_chunk_size", "min_chunk_size", "max_chunk_size"] {
            if let Some(value) = perf.get(key).and_then(Value::as_u64) {
                if !(64 * 1024..=64 * 1024 * 1024).contains(&value) {
                    return Err(FluxError::Invalid(format!(
                        "{key} 必须在 64KB 到 64MB 之间"
                    )));
                }
            }
        }
        if let (Some(min), Some(max)) = (
            perf.get("min_chunk_size").and_then(Value::as_u64),
            perf.get("max_chunk_size").and_then(Value::as_u64),
        ) {
            if min > max {
                return Err(FluxError::Invalid("最小分块不能大于最大分块".into()));
            }
        }
        if let Some(value) = perf
            .get("max_concurrent_per_storage")
            .and_then(Value::as_u64)
        {
            if !(1..=64).contains(&value) {
                return Err(FluxError::Invalid("单云盘并发必须在 1-64 之间".into()));
            }
        }
        if let Some(value) = perf.get("max_buffer_memory_mb").and_then(Value::as_u64) {
            if !(8..=8192).contains(&value) {
                return Err(FluxError::Invalid("写入缓冲区必须在 8MB-8GB 之间".into()));
            }
        }
    }
    if let Some(cache) = patch.get("cache") {
        if let Some(ttl) = cache.get("meta_cache_ttl").and_then(Value::as_u64) {
            if !(1..=86400).contains(&ttl) {
                return Err(FluxError::Invalid("缓存 TTL 必须在 1-86400 秒之间".into()));
            }
        }
        if let Some(depth) = cache.get("preload_depth").and_then(Value::as_u64) {
            if !(1..=64).contains(&depth) {
                return Err(FluxError::Invalid(
                    "目录预加载深度必须在 1-64 层之间".into(),
                ));
            }
        }
    }
    Ok(())
}

fn deep_merge(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                match base_map.get_mut(key) {
                    Some(slot) if slot.is_object() && value.is_object() => {
                        deep_merge(slot, value);
                    }
                    _ => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base, patch) => {
            *base = patch.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mount_configured_from;
    use crate::config::AppConfig;
    use serde_json::json;

    #[test]
    fn setup_wizard_config_counts_as_mount_configured() {
        let mut cfg = AppConfig::default();
        cfg.admin.username = "ops".into();
        cfg.admin.password = "s3cret-pass".into();
        cfg.mount.path = std::env::temp_dir()
            .join("fluxdrive-test-CloudNAS")
            .to_string_lossy()
            .to_string();

        assert!(mount_configured_from(&json!({}), &cfg));

        // 默认 admin/admin 未完成初始化，不应直接开始挂载。
        let mut default_cfg = AppConfig::default();
        default_cfg.mount.path = cfg.mount.path.clone();
        assert!(!mount_configured_from(&json!({}), &default_cfg));
    }

    #[test]
    fn explicit_runtime_setting_wins() {
        let cfg = AppConfig::default();
        assert!(mount_configured_from(
            &json!({ "mount": { "configured": true } }),
            &cfg
        ));
    }
}
