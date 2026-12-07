//! 挂载管理：云盘挂载点与 FUSE 状态。

use crate::protocols::fuse::{mount as mount_fuse, supported as fuse_supported, FuseOptions};
use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::utils::error::FluxError;
use axum::extract::State;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;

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
    let configured = crate::server::handlers::setting::mount_configured_from(&stored);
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
                "status": if record.enabled { "mounted" } else { "disabled" },
                "last_error": record.last_error,
            })
        })
        .collect();
    let active_mount = state
        .fuse_mount
        .lock()
        .expect("fuse mount poisoned")
        .as_ref()
        .map(|path| path.to_string_lossy().to_string());
    ok(json!({
        "fuse_supported": fuse_supported(),
        "mount_point": mount_path,
        "configured": configured,
        "mounted": active_mount.is_some(),
        "active_mount": active_mount,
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
    let stored = crate::server::handlers::setting::load_stored(&state).await;
    let configured = crate::server::handlers::setting::mount_configured_from(&stored);
    let default_path = crate::server::handlers::setting::mount_path_from(&stored, &state);
    if !configured {
        return Err(FluxError::Invalid(
            "默认挂载点尚未配置，请先完成默认挂载点配置（POST /api/setup/mount）".into(),
        )
        .into());
    }
    let path = input.path.unwrap_or(default_path);
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err(FluxError::Invalid("挂载点不能为空".into()).into());
    }
    if !PathBuf::from(&path).is_absolute() {
        return Err(FluxError::Invalid("FUSE 挂载点必须是绝对路径".into()).into());
    }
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
    let vfs = state.vfs.clone();
    let mount_point = PathBuf::from(&path);
    *state.fuse_mount.lock().expect("fuse mount poisoned") = Some(mount_point.clone());
    let active = state.fuse_mount.clone();
    tokio::spawn(async move {
        if let Err(err) = mount_fuse(vfs, mount_point, options).await {
            tracing::error!("手动挂载失败: {err}");
        }
        *active.lock().expect("fuse mount poisoned") = None;
    });
    ok(json!({ "ok": true, "path": path, "message": "挂载请求已提交" }))
}

pub async fn stop_fuse(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    #[cfg(all(unix, feature = "fuse"))]
    {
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
        match result {
            Ok(Ok(())) => {
                *state.fuse_mount.lock().expect("fuse mount poisoned") = None;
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
