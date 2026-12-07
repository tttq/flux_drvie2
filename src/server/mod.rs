//! HTTP 服务装配：管理 API、WebDAV、前端静态资源与 FUSE 自动挂载。

pub mod bootstrap;
pub mod frontend;
pub mod handlers;
pub mod middleware;
pub mod router;

use crate::config::AppConfig;
use crate::core::io_scheduler::IoEngine;
use crate::core::transfer::TaskManager;
use crate::core::vfs::VfsCore;
use crate::protocols::fuse::{mount as mount_fuse, supported as fuse_supported, FuseOptions};
use crate::protocols::webdav_server::{self, DavState};
use crate::storage::manager::StorageManager;
use crate::utils::db::Db;
use crate::utils::error::{FluxError, Result};
use crate::utils::http_client::{HttpClient, RetryPolicy};
use argon2::password_hash::{rand_core::OsRng, SaltString};
use argon2::{Argon2, PasswordHasher};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Session {
    pub username: String,
    pub expires_at: Instant,
}

#[derive(Clone)]
pub struct ServerState {
    pub cfg: Arc<AppConfig>,
    pub db: Db,
    pub vfs: VfsCore,
    pub storages: Arc<StorageManager>,
    pub tasks: Arc<TaskManager>,
    pub sessions: Arc<Mutex<HashMap<String, Session>>>,
    pub login_attempts: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    /// 网盘网页/扫码/设备码授权的临时会话；只保存在内存，重启后需重新授权。
    pub oauth_pending: handlers::oauth::OAuthPending,
    pub started_at: Instant,
    pub webdav_enabled: Arc<AtomicBool>,
    /// 当前 FUSE 挂载点（仅 Unix 平台会写入）。
    pub fuse_mount: Arc<Mutex<Option<std::path::PathBuf>>>,
    /// 持有后台 FUSE 会话，避免挂载被提前卸载。
    pub fuse_guard: Arc<Mutex<Option<crate::protocols::fuse::MountGuard>>>,
    /// 最近一次 FUSE 挂载失败原因，供管理后台展示。
    pub fuse_error: Arc<Mutex<Option<String>>>,
    /// FUSE 已挂载但降级为单用户模式等非致命提示。
    pub fuse_warning: Arc<Mutex<Option<String>>>,
    /// 防止并发触发多次挂载。
    pub fuse_starting: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) dav: DavState,
}

impl ServerState {
    pub fn dav_base(&self) -> String {
        webdav_server::base_path(&self.vfs)
    }
}

/// 从数据库恢复登录会话。进程重启、升级或崩溃恢复后，浏览器不需要重新登录。
async fn load_sessions(db: &Db) -> Result<HashMap<String, Session>> {
    let now = crate::utils::db::now_ms();
    sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now)
        .execute(db.pool())
        .await?;
    let rows = sqlx::query("SELECT token, username, expires_at FROM sessions")
        .fetch_all(db.pool())
        .await?;
    let mut sessions = HashMap::new();
    for row in rows {
        use sqlx::Row;
        let expires_ms: i64 = row.get("expires_at");
        let remaining = expires_ms.saturating_sub(now);
        if remaining <= 0 {
            continue;
        }
        sessions.insert(
            row.get("token"),
            Session {
                username: row.get("username"),
                expires_at: Instant::now() + Duration::from_millis(remaining as u64),
            },
        );
    }
    Ok(sessions)
}

/// 登录成功后把会话写入数据库，供重启后恢复。
pub(crate) async fn persist_session(
    db: &Db,
    token: &str,
    username: &str,
    ttl_seconds: u64,
) -> Result<()> {
    let now = crate::utils::db::now_ms();
    // 顺手清理过期会话，避免长期运行时表无限增长。
    sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
        .bind(now)
        .execute(db.pool())
        .await?;
    let expires_at = now.saturating_add((ttl_seconds as i64).saturating_mul(1000));
    sqlx::query(
        "INSERT INTO sessions (token, username, expires_at, created_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT(token) DO UPDATE SET
             username = excluded.username,
             expires_at = excluded.expires_at",
    )
    .bind(token)
    .bind(username)
    .bind(expires_at)
    .bind(now)
    .execute(db.pool())
    .await?;
    Ok(())
}

/// 退出登录时同步删除持久化会话。
pub(crate) async fn remove_session(db: &Db, token: &str) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE token = ?")
        .bind(token)
        .execute(db.pool())
        .await?;
    Ok(())
}

pub async fn run(cfg: AppConfig) -> Result<()> {
    cfg.validate()?;
    for warning in cfg.warnings() {
        tracing::warn!("{warning}");
    }
    let cfg = Arc::new(cfg);
    tokio::fs::create_dir_all(cfg.data_dir()).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(cfg.data_dir(), std::fs::Permissions::from_mode(0o700))
            .await;
    }
    tokio::fs::create_dir_all(cfg.temp_dir()).await?;

    let db = Db::open(&cfg.db_path()).await?;
    db.migrate().await?;
    seed_webdav_user(&db, &cfg).await?;

    let http = HttpClient::new(&cfg.performance, cfg.performance.rate_limit_per_sec)?;
    let (credential_cipher, credential_key_path) =
        crate::utils::credential::CredentialCipher::load_or_create(&cfg.data_dir())?;
    tracing::info!("云盘凭证密钥: {}", credential_key_path.display());
    let storages = Arc::new(StorageManager::new(
        http.clone(),
        cfg.performance.clone(),
        credential_cipher,
    ));
    storages.load(&db).await?;
    seed_config_storages(&db, &storages, &cfg).await;
    let io = IoEngine::new(&cfg.performance, RetryPolicy::from_config(&cfg.performance));
    io.start_sampler();
    let vfs = VfsCore::new(db.clone(), storages.clone(), io, cfg.clone()).await?;
    let tasks = TaskManager::new(vfs.clone(), db.clone(), cfg.clone());
    tasks.recover().await?;

    let webdav_enabled = Arc::new(AtomicBool::new(cfg.webdav.enable));
    let dav = webdav_server::state(vfs.clone(), webdav_enabled.clone());
    let sessions = load_sessions(&db).await?;
    let state = ServerState {
        cfg: cfg.clone(),
        db,
        vfs,
        storages,
        tasks,
        sessions: Arc::new(Mutex::new(sessions)),
        login_attempts: Arc::new(Mutex::new(HashMap::new())),
        oauth_pending: Arc::new(Mutex::new(HashMap::new())),
        started_at: Instant::now(),
        webdav_enabled,
        fuse_mount: Arc::new(Mutex::new(None)),
        fuse_guard: Arc::new(Mutex::new(None)),
        fuse_error: Arc::new(Mutex::new(None)),
        fuse_warning: Arc::new(Mutex::new(None)),
        fuse_starting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        dav,
    };

    // 恢复上次通过管理后台保存的运行时设置（缓存/预读/分块/WebDAV 开关等）。
    let runtime_settings = handlers::setting::load_stored(&state).await;
    if let Err(err) = handlers::setting::apply_runtime(&state, &runtime_settings).await {
        tracing::warn!("恢复运行时设置失败，将继续使用配置文件默认值: {err}");
    }
    if handlers::setting::mount_configured_from(&runtime_settings, &cfg) {
        let path = handlers::setting::mount_path_from(&runtime_settings, &state);
        match tokio::fs::create_dir_all(&path).await {
            Ok(()) => tracing::info!("默认挂载点: {path}"),
            Err(err) => {
                tracing::warn!("无法创建默认挂载点 {path}: {err}；请登录管理后台修改为可写目录")
            }
        }
    } else {
        tracing::warn!("默认挂载点尚未配置，登录管理后台后将自动进入配置流程");
    }

    if cfg.mount.auto_mount {
        let configured = handlers::setting::mount_configured_from(&runtime_settings, &cfg);
        let mount_path = handlers::setting::mount_path_from(&runtime_settings, &state);
        if !configured {
            tracing::warn!("默认挂载点尚未配置，已跳过 FUSE 自动挂载；请登录管理后台完成配置");
        } else if fuse_supported() {
            if let Some(reason) = crate::protocols::fuse::unavailable_reason() {
                tracing::warn!("当前环境无法进行 FUSE 自动挂载: {reason}");
                if let Ok(mut slot) = state.fuse_error.lock() {
                    *slot = Some(reason);
                }
            } else if state
                .fuse_starting
                .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                tracing::warn!("另一个 FUSE 挂载流程正在进行，跳过自动挂载");
            } else {
                let vfs = state.vfs.clone();
                let path = std::path::PathBuf::from(&mount_path);
                if let Err(err) = tokio::fs::create_dir_all(&path).await {
                    tracing::warn!("无法创建 FUSE 挂载点 {}: {err}", path.display());
                }
                let options = FuseOptions::from(&cfg.mount);
                let requested_allow_other = options.allow_other;
                let active = state.fuse_mount.clone();
                let guard_slot = state.fuse_guard.clone();
                let error_slot = state.fuse_error.clone();
                let warning_slot = state.fuse_warning.clone();
                let starting = state.fuse_starting.clone();
                tokio::spawn(async move {
                    match mount_fuse(vfs, path.clone(), options).await {
                        Ok(guard) => {
                            let warning = if requested_allow_other && !guard.allow_other() {
                                let text = "已退回单用户模式挂载：当前系统未启用 /etc/fuse.conf 的 user_allow_other，文件管理器和其它用户可能看不到挂载内容。请添加 user_allow_other 后重新挂载。".to_string();
                                tracing::warn!("{text}");
                                Some(text)
                            } else {
                                None
                            };
                            *active.lock().expect("fuse mount poisoned") = Some(path.clone());
                            *guard_slot.lock().expect("fuse guard poisoned") = Some(guard);
                            *error_slot.lock().expect("fuse error poisoned") = None;
                            *warning_slot.lock().expect("fuse warning poisoned") = warning;
                            tracing::info!("FUSE 自动挂载成功: {}", path.display());
                        }
                        Err(err) => {
                            tracing::error!("FUSE 自动挂载失败: {err}");
                            *active.lock().expect("fuse mount poisoned") = None;
                            *error_slot.lock().expect("fuse error poisoned") =
                                Some(err.to_string());
                        }
                    }
                    starting.store(false, std::sync::atomic::Ordering::SeqCst);
                });
            }
        } else {
            tracing::warn!(
                "当前平台不支持 FUSE，已跳过自动挂载 {}（可使用 WebDAV）",
                mount_path
            );
        }
    }

    // 定期刷新云盘授权与容量。
    {
        let storages = state.storages.clone();
        let db = state.db.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let failures = storages.refresh_all(&db).await;
                for (id, error) in failures {
                    tracing::warn!(storage = %id, "后台刷新授权失败: {error}");
                }
            }
        });
    }

    // 定期清理审计日志（默认保留 30 天）与过期事件。
    {
        let db = state.db.clone();
        let event_keep = state.cfg.cache.event_retention.max(100);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
            loop {
                ticker.tick().await;
                if let Err(err) = db.prune_history(30, event_keep).await {
                    tracing::warn!("清理历史记录失败: {err}");
                }
            }
        });
    }

    let app = router::build(state.clone());
    let addr = format!("{}:{}", cfg.server.listen, cfg.server.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|err| FluxError::Config(format!("无法监听 {addr}: {err}")))?;
    tracing::info!("管理后台: {}", public_url(&cfg, &addr));
    tracing::info!("WebDAV:   http://{}{}", addr, cfg.webdav.path);
    tracing::info!("数据目录: {}", cfg.data_dir().display());

    // 兼容配置中的 admin.port / webdav.port：为独立端口提供对应路由，端口相同时合并。
    let mut extra_ports: BTreeMap<u16, (bool, bool)> = BTreeMap::new();
    if cfg.admin.enable && cfg.admin.port != cfg.server.port {
        extra_ports.entry(cfg.admin.port).or_default().0 = true;
    }
    let dav_port = cfg.webdav_port();
    if cfg.webdav.enable && dav_port != cfg.server.port {
        extra_ports.entry(dav_port).or_default().1 = true;
    }
    for (port, (admin, dav)) in extra_ports {
        let extra_app = match (admin, dav) {
            (true, true) => router::build(state.clone()),
            (true, false) => router::build_admin_only(state.clone()),
            (false, true) => router::build_webdav_only(state.clone()),
            (false, false) => continue,
        };
        let extra_addr = format!("{}:{}", cfg.server.listen, port);
        let extra_listener = match tokio::net::TcpListener::bind(&extra_addr).await {
            Ok(listener) => listener,
            Err(err) => {
                tracing::warn!("附加监听 {extra_addr} 失败: {err}");
                continue;
            }
        };
        tracing::info!("附加服务监听: http://{extra_addr}");
        tokio::spawn(async move {
            if let Err(err) = axum::serve(extra_listener, extra_app).await {
                tracing::warn!("附加 HTTP 服务异常: {err}");
            }
        });
    }

    let shutdown_state = state.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("收到退出信号，正在提交未完成的写入…");
        })
        .await
        .map_err(|err| FluxError::Internal(format!("HTTP 服务异常: {err}")))?;

    shutdown_state.vfs.flush_all().await;
    // 中断运行中的任务，等待下次启动后继续。
    if let Ok(active) = shutdown_state.tasks.list(200, Some("running")).await {
        for task in active {
            let _ = shutdown_state.tasks.pause(&task.id).await;
        }
    }
    Ok(())
}

fn public_url(cfg: &AppConfig, addr: &str) -> String {
    if let Some(url) = &cfg.server.public_url {
        return url.clone();
    }
    let host = if cfg.server.listen == "0.0.0.0" || cfg.server.listen == "::" {
        addr.rsplit_once(':')
            .map(|(_, port)| format!("127.0.0.1:{port}"))
            .unwrap_or_else(|| addr.to_string())
    } else {
        addr.to_string()
    };
    format!("http://{host}")
}

async fn seed_config_storages(db: &Db, storages: &StorageManager, cfg: &AppConfig) {
    if cfg.storages.is_empty() {
        return;
    }
    let existing = storages.list();
    for item in &cfg.storages {
        let mount_path = item.mount_path();
        if existing
            .iter()
            .any(|record| record.name == item.name || record.mount_path == mount_path)
        {
            continue;
        }
        let config = match serde_json::to_value(&item.options) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(storage = %item.name, "配置云盘参数序列化失败: {err}");
                continue;
            }
        };
        let root_path = item.root_path();
        let encrypt_enabled = item.encrypt_enabled(cfg.security.enabled);
        match storages
            .add(
                db,
                &item.name,
                &item.provider,
                &mount_path,
                &root_path,
                item.cache_enabled,
                encrypt_enabled,
                config,
                item.enabled,
            )
            .await
        {
            Ok(record) => tracing::info!(
                storage = %record.name,
                provider = %record.provider,
                mount = %record.mount_path,
                "已从配置文件注册云盘"
            ),
            Err(err) => tracing::warn!(
                storage = %item.name,
                provider = %item.provider,
                "配置文件中的云盘注册失败（服务继续启动）: {err}"
            ),
        }
    }
}

async fn seed_webdav_user(db: &Db, cfg: &AppConfig) -> Result<()> {
    let password =
        if cfg.admin.password.starts_with("$argon2") || cfg.admin.password.starts_with("plain:") {
            cfg.admin.password.clone()
        } else {
            let salt = SaltString::generate(&mut OsRng);
            Argon2::default()
                .hash_password(cfg.admin.password.as_bytes(), &salt)
                .map_err(|err| FluxError::Internal(format!("生成 WebDAV 默认密码失败: {err}")))?
                .to_string()
        };
    let existing: Option<String> =
        sqlx::query_scalar("SELECT id FROM webdav_users WHERE username = ?")
            .bind(&cfg.admin.username)
            .fetch_optional(db.pool())
            .await?;
    if let Some(id) = existing {
        // 配置中的管理后台密码是 WebDAV 默认账号的权威来源，重启后保持一致。
        sqlx::query("UPDATE webdav_users SET password_hash = ?, enabled = 1 WHERE id = ?")
            .bind(password)
            .bind(id)
            .execute(db.pool())
            .await?;
        return Ok(());
    }
    let other: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM webdav_users")
        .fetch_one(db.pool())
        .await?;
    if other > 0 {
        tracing::warn!(
            "数据库已有 WebDAV 用户，但缺少管理后台默认账号 {}，将补建",
            cfg.admin.username
        );
    }
    sqlx::query(
        "INSERT INTO webdav_users (id, username, password_hash, root_path, read_only, enabled, created_at)
         VALUES (?, ?, ?, '/', 0, 1, ?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&cfg.admin.username)
    .bind(password)
    .bind(crate::utils::db::now_ms())
    .execute(db.pool())
    .await?;
    tracing::info!(
        "已创建默认 WebDAV 用户 {}（密码同管理后台，请尽快修改）",
        cfg.admin.username
    );
    Ok(())
}

/// 供 CLI 使用的轻量健康检查入口（不启动服务）。
pub async fn check_config(cfg: &AppConfig) -> Result<()> {
    cfg.validate()?;
    let db = Db::open(&cfg.db_path()).await?;
    db.migrate().await?;
    let _ = db.table_count("storages").await?;
    let _ = Ordering::Relaxed;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{load_sessions, persist_session, remove_session, Db};

    #[tokio::test]
    async fn sessions_survive_process_reload() {
        let db = Db::open_memory().await.unwrap();
        persist_session(&db, "token-1", "admin", 3600)
            .await
            .unwrap();
        let loaded = load_sessions(&db).await.unwrap();
        assert_eq!(loaded.get("token-1").unwrap().username, "admin");

        remove_session(&db, "token-1").await.unwrap();
        assert!(load_sessions(&db).await.unwrap().is_empty());
    }
}
