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
use std::time::Instant;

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
    pub(crate) dav: DavState,
}

impl ServerState {
    pub fn dav_base(&self) -> String {
        webdav_server::base_path(&self.vfs)
    }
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
    let state = ServerState {
        cfg: cfg.clone(),
        db,
        vfs,
        storages,
        tasks,
        sessions: Arc::new(Mutex::new(HashMap::new())),
        login_attempts: Arc::new(Mutex::new(HashMap::new())),
        oauth_pending: Arc::new(Mutex::new(HashMap::new())),
        started_at: Instant::now(),
        webdav_enabled,
        fuse_mount: Arc::new(Mutex::new(None)),
        dav,
    };

    // 恢复上次通过管理后台保存的运行时设置（缓存/预读/分块/WebDAV 开关等）。
    let runtime_settings = handlers::setting::load_stored(&state).await;
    if let Err(err) = handlers::setting::apply_runtime(&state, &runtime_settings).await {
        tracing::warn!("恢复运行时设置失败，将继续使用配置文件默认值: {err}");
    }
    if handlers::setting::mount_configured_from(&runtime_settings) {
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
        let configured = handlers::setting::mount_configured_from(&runtime_settings);
        let mount_path = handlers::setting::mount_path_from(&runtime_settings, &state);
        if !configured {
            tracing::warn!("默认挂载点尚未配置，已跳过 FUSE 自动挂载；请登录管理后台完成配置");
        } else if fuse_supported() {
            let vfs = state.vfs.clone();
            let path = std::path::PathBuf::from(&mount_path);
            if let Err(err) = tokio::fs::create_dir_all(&path).await {
                tracing::warn!("无法创建 FUSE 挂载点 {}: {err}", path.display());
            }
            let options = FuseOptions::from(&cfg.mount);
            let active = state.fuse_mount.clone();
            *active.lock().expect("fuse mount poisoned") = Some(path.clone());
            tokio::spawn(async move {
                if let Err(err) = mount_fuse(vfs, path, options).await {
                    tracing::error!("FUSE 挂载失败: {err}");
                    *active.lock().expect("fuse mount poisoned") = None;
                }
            });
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
