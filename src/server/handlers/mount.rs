//! 挂载管理：云盘挂载点与 FUSE 状态。

use crate::protocols::fuse::{
    mount as mount_fuse, supported as fuse_supported, unavailable_reason, FuseOptions,
};
use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::utils::error::FluxError;
use axum::extract::State;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

#[derive(Debug, Deserialize, Default)]
pub struct FuseInput {
    pub path: Option<String>,
    pub allow_other: Option<bool>,
    pub read_only: Option<bool>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

pub async fn list(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let stored = crate::server::handlers::setting::load_stored(&state).await;
    let mount_path = crate::server::handlers::setting::mount_path_from(&stored, &state);
    let configured = crate::server::handlers::setting::mount_configured_from(&stored, &state.cfg);
    let active_mount = state
        .fuse_mount
        .lock()
        .expect("fuse mount poisoned")
        .as_ref()
        .map(|path| path.to_string_lossy().to_string());
    let fuse_mounted = active_mount.is_some();
    let storages = state.storages.list();
    let mount_points: Vec<Value> = storages
        .into_iter()
        .map(|record| {
            json!({
                "name": record.name,
                "mount_path": record.mount_path,
                "root_path": record.root_path,
                "cache_enabled": record.cache_enabled,
                "encrypt_enabled": record.encrypt_enabled,
                "provider": record.provider,
                "enabled": record.enabled,
                // 云盘“已启用”不等于 FUSE 已经挂载；未挂载时明确显示“待挂载”。
                "status": if !record.enabled { "disabled" } else if fuse_mounted { "mounted" } else { "ready" },
                "last_error": record.last_error,
            })
        })
        .collect();
    let unavailable = unavailable_reason();
    let last_error = state
        .fuse_error
        .lock()
        .expect("fuse error poisoned")
        .clone();
    let warning = state
        .fuse_warning
        .lock()
        .expect("fuse warning poisoned")
        .clone();
    ok(json!({
        "fuse_supported": fuse_supported(),
        "fuse_available": fuse_supported() && unavailable.is_none(),
        "fuse_reason": unavailable,
        "mount_point": mount_path,
        "configured": configured,
        "mounted": active_mount.is_some(),
        "active_mount": active_mount,
        "last_error": last_error,
        "warning": warning,
        "auto_mount": state.cfg.mount.auto_mount,
        "read_only": state.cfg.mount.read_only,
        "allow_other": state.cfg.mount.allow_other,
        "storages": mount_points,
    }))
}

pub async fn start_fuse(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Json(input): Json<FuseInput>,
) -> ApiResult<Value> {
    if !fuse_supported() {
        return Err(
            FluxError::Unsupported("当前平台不支持 FUSE（Windows 请使用 WebDAV）".into()).into(),
        );
    }
    if let Some(reason) = unavailable_reason() {
        return Err(FluxError::Unsupported(reason).into());
    }
    let stored = crate::server::handlers::setting::load_stored(&state).await;
    let configured = crate::server::handlers::setting::mount_configured_from(&stored, &state.cfg);
    let default_path = crate::server::handlers::setting::mount_path_from(&stored, &state);
    if !configured {
        return Err(FluxError::Invalid(
            "默认挂载点尚未配置，请先完成默认挂载点配置（POST /api/setup/mount）".into(),
        )
        .into());
    }
    let path = input.path.clone().unwrap_or(default_path);
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err(FluxError::Invalid("挂载点不能为空".into()).into());
    }
    if !PathBuf::from(&path).is_absolute() {
        return Err(FluxError::Invalid("FUSE 挂载点必须是绝对路径".into()).into());
    }
    if state.fuse_starting.swap(true, Ordering::SeqCst) {
        return Err(FluxError::Conflict("正在挂载中，请稍候".into()).into());
    }
    // 后面的每个返回路径都必须复位 starting 标记。
    let result = start_fuse_inner(&state, input, path).await;
    state.fuse_starting.store(false, Ordering::SeqCst);
    result
}

async fn start_fuse_inner(state: &ServerState, input: FuseInput, path: String) -> ApiResult<Value> {
    tokio::fs::create_dir_all(&path)
        .await
        .map_err(|err| FluxError::Config(format!("无法创建挂载点 {path}: {err}")))?;
    {
        let active = state.fuse_mount.lock().expect("fuse mount poisoned");
        if let Some(current) = active.as_ref() {
            return Err(FluxError::Conflict(format!(
                "已有 FUSE 挂载点 {}，请先卸载",
                current.display()
            ))
            .into());
        }
    }
    let mut options = FuseOptions::from(&state.cfg.mount);
    if let Some(allow_other) = input.allow_other {
        options.allow_other = allow_other;
    }
    if let Some(read_only) = input.read_only {
        options.read_only = read_only;
    }
    if let Some(uid) = input.uid {
        options.default_uid = uid;
    }
    if let Some(gid) = input.gid {
        options.default_gid = gid;
    }
    let mount_point = PathBuf::from(&path);
    let requested_allow_other = options.allow_other;
    match mount_fuse(state.vfs.clone(), mount_point.clone(), options).await {
        Ok(guard) => {
            let warning = if requested_allow_other && !guard.allow_other() {
                let text = "已退回单用户模式挂载：当前系统未启用 /etc/fuse.conf 的 user_allow_other，文件管理器和其它用户可能看不到挂载内容。请添加 user_allow_other 后重新挂载。".to_string();
                tracing::warn!("{text}");
                Some(text)
            } else {
                None
            };
            *state.fuse_mount.lock().expect("fuse mount poisoned") = Some(mount_point);
            *state.fuse_guard.lock().expect("fuse guard poisoned") = Some(guard);
            *state.fuse_error.lock().expect("fuse error poisoned") = None;
            *state.fuse_warning.lock().expect("fuse warning poisoned") = warning.clone();
            ok(json!({ "ok": true, "path": path, "message": "挂载成功", "warning": warning }))
        }
        Err(err) => {
            let message = err.to_string();
            tracing::error!("手动挂载失败: {message}");
            *state.fuse_error.lock().expect("fuse error poisoned") = Some(message.clone());
            Err(err.into())
        }
    }
}

pub async fn stop_fuse(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    #[cfg(all(unix, feature = "fuse"))]
    {
        if state.fuse_starting.swap(true, Ordering::SeqCst) {
            return Err(FluxError::Conflict("正在挂载中，请稍候".into()).into());
        }
        let guard = state.fuse_guard.lock().expect("fuse guard poisoned").take();
        if let Some(guard) = guard {
            let joined = tokio::task::spawn_blocking(move || guard.unmount()).await;
            if let Err(err) = joined {
                state.fuse_starting.store(false, Ordering::SeqCst);
                return Err(FluxError::Internal(format!("卸载任务异常: {err}")).into());
            }
            *state.fuse_mount.lock().expect("fuse mount poisoned") = None;
            *state.fuse_warning.lock().expect("fuse warning poisoned") = None;
            state.fuse_starting.store(false, Ordering::SeqCst);
            return ok(json!({ "ok": true }));
        }
        // 兼容旧版本/外部建立的挂载：没有会话句柄时退回 fusermount。
        let stored = crate::server::handlers::setting::load_stored(&state).await;
        let fallback = crate::server::handlers::setting::mount_path_from(&stored, &state);
        let path = state
            .fuse_mount
            .lock()
            .expect("fuse mount poisoned")
            .clone()
            .unwrap_or_else(|| PathBuf::from(fallback));
        let result = tokio::task::spawn_blocking(move || {
            for helper in ["fusermount3", "fusermount"] {
                match std::process::Command::new(helper)
                    .arg("-u")
                    .arg(&path)
                    .status()
                {
                    Ok(status) if status.success() => return Ok(()),
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(FluxError::Internal(format!("执行 {helper} 失败: {err}")))
                    }
                }
            }
            Err(FluxError::Internal(
                "卸载失败：未找到 fusermount3/fusermount，或挂载点未挂载".into(),
            ))
        })
        .await;
        state.fuse_starting.store(false, Ordering::SeqCst);
        match result {
            Ok(Ok(())) => {
                *state.fuse_mount.lock().expect("fuse mount poisoned") = None;
                *state.fuse_error.lock().expect("fuse error poisoned") = None;
                *state.fuse_warning.lock().expect("fuse warning poisoned") = None;
                ok(json!({ "ok": true }))
            }
            Ok(Err(err)) => Err(err.into()),
            Err(err) => Err(FluxError::Internal(format!("卸载任务异常: {err}")).into()),
        }
    }
    #[cfg(not(all(unix, feature = "fuse")))]
    {
        let _ = &state;
        Err(FluxError::Unsupported(
            "当前构建不支持 FUSE 挂载（Windows 请使用 WebDAV；macOS 预编译包未启用 macFUSE）"
                .into(),
        )
        .into())
    }
}
