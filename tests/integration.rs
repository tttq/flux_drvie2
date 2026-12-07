//! FluxDrive 集成测试：哈希、配置、本地适配器、VFS、加密与跨云复制任务。

use axum::body::Body;
use axum::http::{Request, StatusCode};
use bytes::Bytes;
use flux_drive2::config::AppConfig;
use flux_drive2::core::io_scheduler::IoEngine;
use flux_drive2::core::transfer::TaskManager;
use flux_drive2::core::vfs::VfsCore;
use flux_drive2::storage::local::LocalProvider;
use flux_drive2::storage::manager::StorageManager;
use flux_drive2::storage::traits::StorageProvider;
use flux_drive2::utils::db::Db;
use flux_drive2::utils::hash;
use flux_drive2::utils::http_client::{HttpClient, RetryPolicy};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

async fn build_vfs(
    root: &Path,
    encrypt_password: Option<&str>,
    encrypted_paths: Vec<String>,
) -> (VfsCore, Arc<StorageManager>, Db, Arc<AppConfig>) {
    let mut cfg = AppConfig::default();
    cfg.server.data_dir = root.join("data");
    cfg.security.encrypt_password = encrypt_password.map(|value| value.to_string());
    cfg.security.encrypted_paths = encrypted_paths;
    cfg.cache.dir_preload = false;
    cfg.validate().expect("测试配置应合法");

    let db = Db::open_memory().await.expect("打开内存数据库");
    let perf = cfg.performance.clone();
    let http = HttpClient::new(&perf, 0).expect("创建 HTTP 客户端");
    let storages = Arc::new(StorageManager::new(
        http,
        perf.clone(),
        flux_drive2::utils::credential::CredentialCipher::new([7u8; 32]),
    ));
    let io = IoEngine::new(&perf, RetryPolicy::default());
    let cfg = Arc::new(cfg);
    let vfs = VfsCore::new(db.clone(), storages.clone(), io, cfg.clone())
        .await
        .expect("创建 VFS");

    let store = root.join("store");
    let record = storages
        .add(
            &db,
            "本地测试",
            "local",
            "/local",
            "/",
            true,
            false,
            json!({ "path": store.to_string_lossy() }),
            true,
        )
        .await
        .expect("注册本地云盘");
    vfs.sync_storage(&record).await.expect("同步本地云盘");
    (vfs, storages, db, cfg)
}

#[tokio::test]
async fn security_password_is_generated_and_persisted() {
    let dir = TempDir::new().unwrap();
    let (_vfs, _storages, db, cfg) = build_vfs(dir.path(), None, Vec::new()).await;
    let password = db
        .get_setting("security.encrypt_password")
        .await
        .unwrap()
        .expect("首次启动应生成加密主密钥");
    assert!(password.len() >= 40, "应为 32 字节随机值的 Base64 编码");
    let key_file = cfg.data_dir().join("security.encrypt_password");
    assert_eq!(
        std::fs::read_to_string(&key_file).unwrap().trim(),
        password,
        "数据库与密钥文件保存内容应一致"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "Unix 下密钥文件必须为 0600");
    }
}

#[tokio::test]
async fn vfs_encrypted_mount_shows_existing_plaintext_files() {
    let dir = TempDir::new().unwrap();
    let (vfs, storages, db, _cfg) = build_vfs(dir.path(), Some("test-password"), Vec::new()).await;
    let store = dir.path().join("plain-store");
    std::fs::create_dir_all(store.join("sub")).unwrap();
    std::fs::write(store.join("existing.txt"), b"existing plaintext").unwrap();
    std::fs::write(store.join("sub/nested.txt"), b"nested plaintext").unwrap();

    let record = storages
        .add(
            &db,
            "含历史明文文件",
            "local",
            "/plain",
            "/",
            true,
            true,
            json!({ "path": store.to_string_lossy() }),
            true,
        )
        .await
        .expect("注册加密云盘");
    assert!(record.encrypt_enabled);
    vfs.sync_storage(&record).await.expect("同步加密云盘");

    let root = vfs.resolve_path("/plain").await.expect("挂载点");
    assert!(root.encrypted);
    let names: Vec<String> = vfs
        .readdir(root.inode)
        .await
        .unwrap()
        .into_iter()
        .map(|node| node.name)
        .collect();
    assert!(names.contains(&"existing.txt".to_string()));
    assert!(names.contains(&"sub".to_string()));

    // 云端历史明文文件在加密挂载点里仍应可见、可读。
    let existing = vfs
        .resolve_path("/plain/existing.txt")
        .await
        .expect("历史明文文件应可见");
    assert!(!existing.encrypted);
    let data = vfs.read(existing.inode, 0, 64).await.unwrap();
    assert_eq!(&data[..], b"existing plaintext");
    // 同一加密目录内重命名历史明文文件，应保持明文名而不是拒绝。
    vfs.rename(
        root.inode,
        "existing.txt",
        root.inode,
        "renamed.txt",
        "test",
    )
    .await
    .expect("加密目录内应能重命名明文文件");
    let renamed = vfs
        .resolve_path("/plain/renamed.txt")
        .await
        .expect("重命名后的明文文件应可见");
    assert!(!renamed.encrypted);
    assert!(
        store.join("renamed.txt").is_file(),
        "重命名后云端应仍是明文名"
    );

    let nested = vfs
        .resolve_path("/plain/sub/nested.txt")
        .await
        .expect("历史明文目录内容应可见");
    assert!(!nested.encrypted);
    let data = vfs.read(nested.inode, 0, 64).await.unwrap();
    assert_eq!(&data[..], b"nested plaintext");

    // 通过加密挂载点新建的文件仍然使用加密名和加密内容。
    let created = vfs
        .create(root.inode, "new-from-fuse.txt", 0o644, 0, 0)
        .await
        .unwrap();
    assert!(created.encrypted);
    vfs.write(created.inode, 0, b"new encrypted payload")
        .await
        .unwrap();
    vfs.flush(created.inode, "test").await.unwrap();
    for entry in std::fs::read_dir(&store).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        assert!(!name.contains("new-from-fuse"), "新文件不应以明文名落盘");
    }
}

#[tokio::test]
async fn storage_mount_settings_are_independent_and_deduplicated() {
    let dir = TempDir::new().unwrap();
    let (vfs, storages, db, _cfg) = build_vfs(dir.path(), Some("test-password"), Vec::new()).await;
    let path = storages
        .next_available_mount_path(&db, "/local", None)
        .await
        .unwrap();
    assert_eq!(path, "/local-2");

    std::fs::create_dir_all(dir.path().join("store2/sub")).unwrap();
    let record = storages
        .add(
            &db,
            "第二个本地盘",
            "local",
            &path,
            "/sub",
            false,
            true,
            json!({ "path": dir.path().join("store2").to_string_lossy() }),
            true,
        )
        .await
        .expect("注册第二个挂载路径");
    assert_eq!(record.root_path, "/sub");
    assert!(!record.cache_enabled);
    assert!(record.encrypt_enabled);
    vfs.sync_storage(&record).await.expect("同步第二个挂载点");

    // 从数据库读取，确认挂载路径、根目录、缓存与加密开关独立保存。
    let row: (String, i64, i64) = sqlx::query_as(
        "SELECT root_path, cache_enabled, encrypt_enabled FROM storages WHERE mount_path = ?",
    )
    .bind("/local-2")
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(row.0, "/sub");
    assert_eq!(row.1, 0);
    assert_eq!(row.2, 1);
}

#[test]
fn hash_known_vectors() {
    assert_eq!(
        hash::sha1_hex(b"abc"),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        hash::sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(hash::md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
}

#[test]
fn config_roundtrip_and_duplicate_mount_rejected() {
    let mut cfg = AppConfig::default();
    cfg.server.port = 19999;
    cfg.webdav.path = "/dav".into();
    cfg.validate().expect("默认配置合法");
    let text = cfg.to_toml().expect("序列化配置");
    let parsed: AppConfig = toml::from_str(&text).expect("配置可反序列化");
    assert_eq!(parsed.server.port, 19999);
    assert_eq!(parsed.mount.path, "/CloudNAS");

    let mut bad = AppConfig::default();
    bad.storages.push(flux_drive2::config::StorageConfig {
        provider: "local".into(),
        name: "a".into(),
        mount_path: Some("/same".into()),
        root_path: "/".into(),
        cache_enabled: true,
        encrypt_enabled: None,
        enabled: true,
        options: toml::Table::new(),
    });
    bad.storages.push(flux_drive2::config::StorageConfig {
        provider: "local".into(),
        name: "b".into(),
        mount_path: Some("/same".into()),
        root_path: "/".into(),
        cache_enabled: true,
        encrypt_enabled: None,
        enabled: true,
        options: toml::Table::new(),
    });
    assert!(bad.validate().is_err(), "重复挂载点必须被拒绝");
}

#[tokio::test]
async fn local_provider_crud_and_range() {
    let dir = TempDir::new().unwrap();
    let provider = LocalProvider::new("local", &json!({ "path": dir.path().to_string_lossy() }))
        .expect("创建本地适配器");
    provider.create_dir("/", "docs").await.unwrap();
    let payload = Bytes::from_static(b"0123456789abcdef");
    let reader = Box::new(std::io::Cursor::new(payload.to_vec()));
    let meta = provider
        .upload_file("/docs", "test.txt", payload.len() as u64, reader)
        .await
        .unwrap();
    assert_eq!(meta.size, 16);
    let list = provider.list_dir("/docs").await.unwrap();
    assert_eq!(list.len(), 1);
    let ranged = provider.read_range(&meta.file_id, 4, 6).await.unwrap();
    assert_eq!(&ranged[..], b"456789");
    provider
        .move_file(&meta.file_id, "/docs", Some("renamed.txt"))
        .await
        .unwrap();
    let moved = provider.get_meta("/docs/renamed.txt").await.unwrap();
    assert_eq!(moved.name, "renamed.txt");
    provider.delete("/docs").await.unwrap();
    assert!(provider.get_meta("/docs").await.is_err());
}

#[tokio::test]
async fn vfs_new_mount_lists_existing_cloud_files_immediately() {
    let dir = TempDir::new().unwrap();
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("existing.txt"), b"cloud data").unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.unwrap();
    let entries = vfs.readdir(root.inode).await.unwrap();
    assert!(
        entries.iter().any(|node| node.name == "existing.txt"),
        "新挂载点首次 readdir 应立即可见云端已有文件: {entries:?}"
    );
}

#[tokio::test]
async fn vfs_create_write_read_rename_delete() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.expect("本地挂载点存在");
    assert!(root.is_dir);
    let folder = vfs
        .mkdir(root.inode, "docs", 0o755, 0, 0, "test")
        .await
        .unwrap();
    let file = vfs
        .create(folder.inode, "hello.txt", 0o644, 0, 0)
        .await
        .unwrap();
    assert!(!file.encrypted);
    vfs.write(file.inode, 0, b"hello ").await.unwrap();
    vfs.write(file.inode, 6, b"world").await.unwrap();
    let pending = vfs.read(file.inode, 0, 11).await.unwrap();
    assert_eq!(&pending[..], b"hello world");

    vfs.flush(file.inode, "test").await.unwrap();
    let node = vfs.resolve_path("/local/docs/hello.txt").await.unwrap();
    assert_eq!(node.size, 11);
    assert!(
        !node.file_id.starts_with("pending:"),
        "flush 后应上传到云盘"
    );
    let data = vfs.read(node.inode, 0, 11).await.unwrap();
    assert_eq!(&data[..], b"hello world");
    let ranged = vfs.read(node.inode, 6, 5).await.unwrap();
    assert_eq!(&ranged[..], b"world");

    vfs.rename(
        folder.inode,
        "hello.txt",
        folder.inode,
        "renamed.txt",
        "test",
    )
    .await
    .unwrap();
    assert!(vfs.resolve_path("/local/docs/hello.txt").await.is_err());
    assert_eq!(
        vfs.resolve_path("/local/docs/renamed.txt")
            .await
            .unwrap()
            .size,
        11
    );

    vfs.delete_path("/local/docs", "test").await.unwrap();
    assert!(vfs.resolve_path("/local/docs").await.is_err());
}

#[tokio::test]
async fn vfs_empty_file_persists_on_flush() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.unwrap();
    let file = vfs
        .create(root.inode, "empty.txt", 0o644, 0, 0)
        .await
        .unwrap();
    vfs.flush(file.inode, "test").await.unwrap();

    let node = vfs.resolve_path("/local/empty.txt").await.unwrap();
    assert_eq!(node.size, 0);
    assert!(
        !node.file_id.starts_with("pending:"),
        "空文件也必须在关闭时上传"
    );
    let cloud = dir.path().join("store").join("empty.txt");
    assert!(cloud.is_file(), "云端应存在空文件");
    assert_eq!(std::fs::metadata(cloud).unwrap().len(), 0);
}

#[tokio::test]
async fn storage_credentials_are_encrypted_at_rest() {
    let dir = TempDir::new().unwrap();
    let (_vfs, storages, db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let raw: String = sqlx::query_scalar("SELECT config FROM storages ORDER BY created_at LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(raw.starts_with("enc:v1:"), "云盘配置应加密落库");
    let id: String = sqlx::query_scalar("SELECT id FROM storages ORDER BY created_at LIMIT 1")
        .fetch_one(db.pool())
        .await
        .unwrap();
    let decrypted = storages.config(&id).unwrap();
    assert!(decrypted.get("path").and_then(|v| v.as_str()).is_some());
}

#[tokio::test]
async fn vfs_encrypts_names_and_contents() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(
        dir.path(),
        Some("correct horse battery staple"),
        vec!["/local/secret".into()],
    )
    .await;
    let secret_dir = vfs
        .mkdir_path("/local/secret", 0o755, 0, 0, "test")
        .await
        .expect("创建加密目录");
    assert!(secret_dir.encrypted);
    let file = vfs
        .create(secret_dir.inode, "plain-name.txt", 0o644, 0, 0)
        .await
        .unwrap();
    assert!(file.encrypted);
    let plaintext = b"top secret payload - flux drive";
    vfs.write(file.inode, 0, plaintext).await.unwrap();
    vfs.flush(file.inode, "test").await.unwrap();

    let read = vfs
        .resolve_path("/local/secret/plain-name.txt")
        .await
        .unwrap();
    assert_eq!(read.size, plaintext.len() as u64);
    let data = vfs
        .read(read.inode, 0, plaintext.len() as u64)
        .await
        .unwrap();
    assert_eq!(&data[..], plaintext);

    // 云端落盘的文件名与内容都不应包含明文。
    let mut found = false;
    for entry in walkdir(dir.path().join("store")) {
        let name = entry
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();
        if name.contains("plain-name") {
            panic!("云端文件名泄漏明文: {name}");
        }
        if entry.is_file() {
            let bytes = std::fs::read(&entry).unwrap();
            assert!(
                !bytes
                    .windows(plaintext.len())
                    .any(|window| window == plaintext),
                "云端内容不应包含明文"
            );
            found = true;
        }
    }
    assert!(found, "应至少有一个加密文件落盘");

    // 加密文件名必须完整往返，超长名称拒绝写入而不是截断。
    let long_name = "长".repeat(200);
    let err = vfs
        .create(secret_dir.inode, &long_name, 0o644, 0, 0)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        flux_drive2::utils::error::FluxError::Invalid(_)
    ));
}

fn walkdir(root: impl AsRef<Path>) -> Vec<std::path::PathBuf> {
    let mut result = Vec::new();
    let mut stack = vec![root.as_ref().to_path_buf()];
    while let Some(path) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                result.push(path);
            }
        }
    }
    result
}

#[tokio::test]
async fn webdav_root_trailing_slash_is_routed() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let app = flux_drive2::protocols::webdav_server::router(vfs);
    for uri in ["/dav", "/dav/"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PROPFIND")
                    .uri(uri)
                    .header("Depth", "0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{uri} 应进入 WebDAV 处理器并要求认证"
        );
    }
}

#[tokio::test]
async fn webdav_lock_proppatch_and_range_roundtrip() {
    use base64::Engine;
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.unwrap();
    let file = vfs
        .create(root.inode, "dav.txt", 0o644, 0, 0)
        .await
        .unwrap();
    vfs.write(file.inode, 0, b"0123456789").await.unwrap();
    vfs.flush(file.inode, "test").await.unwrap();
    sqlx::query(
        "INSERT INTO webdav_users (id, username, password_hash, root_path, read_only, enabled, created_at)
         VALUES (?, ?, ?, ?, 0, 1, ?)",
    )
    .bind("dav-user")
    .bind("davuser")
    .bind("plain:davpass")
    .bind("/local")
    .bind(flux_drive2::utils::db::now_ms())
    .execute(db.pool())
    .await
    .unwrap();
    let app = flux_drive2::protocols::webdav_server::router(vfs);
    let auth = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("davuser:davpass")
    );
    let request = |method: &str, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", &auth)
    };

    // Range GET 必须返回 206 与正确片段。
    let response = app
        .clone()
        .oneshot(
            request("GET", "/dav/dav.txt")
                .header("Range", "bytes=2-5")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"2345");

    // LOCK 后无锁令牌的 PUT 必须被拒绝。
    let lock_body = r#"<?xml version="1.0"?><D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner><D:href>davuser</D:href></D:owner></D:lockinfo>"#;
    let response = app
        .clone()
        .oneshot(
            request("LOCK", "/dav/dav.txt")
                .header("Depth", "0")
                .header("Timeout", "Second-600")
                .header("Content-Type", "application/xml")
                .body(Body::from(lock_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let token_start = body.find("<D:locktoken><D:href>").unwrap() + "<D:locktoken><D:href>".len();
    let token_end = body[token_start..].find("</D:href>").unwrap() + token_start;
    let token = body[token_start..token_end].to_string();
    assert!(token.starts_with("opaquelocktoken:"));

    let response = app
        .clone()
        .oneshot(
            request("PUT", "/dav/dav.txt")
                .body(Body::from("blocked"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::LOCKED);

    let if_header = format!("(<{token}>)");
    let response = app
        .clone()
        .oneshot(
            request("PUT", "/dav/dav.txt")
                .header("If", &if_header)
                .body(Body::from("updated"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // PROPPATCH 写入自定义属性，PROPFIND 应回显。
    let patch = r#"<?xml version="1.0"?><D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><D:getcontentlanguage>zh-CN</D:getcontentlanguage></D:prop></D:set></D:propertyupdate>"#;
    let response = app
        .clone()
        .oneshot(
            request("PROPPATCH", "/dav/dav.txt")
                .header("If", &if_header)
                .header("Content-Type", "application/xml")
                .body(Body::from(patch))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    let response = app
        .clone()
        .oneshot(
            request("PROPFIND", "/dav/dav.txt")
                .header("Depth", "0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("<D:getcontentlanguage>zh-CN</D:getcontentlanguage>"));

    let response = app
        .clone()
        .oneshot(
            request("UNLOCK", "/dav/dav.txt")
                .header("Lock-Token", format!("<{token}>"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn vfs_rejects_rename_into_self_or_across_mounts() {
    let dir = TempDir::new().unwrap();
    let (vfs, storages, db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.expect("本地挂载点");
    let a = vfs
        .mkdir(root.inode, "a", 0o755, 0, 0, "test")
        .await
        .unwrap();
    let b = vfs.mkdir(a.inode, "b", 0o755, 0, 0, "test").await.unwrap();
    let err = vfs
        .rename(root.inode, "a", b.inode, "a-moved", "test")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        flux_drive2::utils::error::FluxError::Invalid(_)
    ));

    let other = storages
        .add(
            &db,
            "第二个本地盘",
            "local",
            "/local2",
            "/",
            true,
            false,
            json!({ "path": dir.path().join("store2").to_string_lossy() }),
            true,
        )
        .await
        .expect("注册第二个本地盘");
    vfs.sync_storage(&other).await.unwrap();
    let other_root = vfs.resolve_path("/local2").await.unwrap();
    let err = vfs
        .rename(root.inode, "a", other_root.inode, "a", "test")
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        flux_drive2::utils::error::FluxError::Unsupported(_)
    ));
}

#[tokio::test]
async fn vfs_copy_overwrite_keeps_target_consistent() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.unwrap();
    let source = vfs
        .create(root.inode, "source.txt", 0o644, 0, 0)
        .await
        .unwrap();
    vfs.write(source.inode, 0, b"new-content").await.unwrap();
    vfs.flush(source.inode, "test").await.unwrap();
    let target = vfs
        .create(root.inode, "target.txt", 0o644, 0, 0)
        .await
        .unwrap();
    vfs.write(target.inode, 0, b"old-content").await.unwrap();
    vfs.flush(target.inode, "test").await.unwrap();

    let source_node = vfs.resolve_path("/local/source.txt").await.unwrap();
    vfs.copy_file(
        source_node.inode,
        root.inode,
        "target.txt",
        true,
        None,
        "test",
    )
    .await
    .expect("覆盖复制成功");
    let copied = vfs.resolve_path("/local/target.txt").await.unwrap();
    let data = vfs.read(copied.inode, 0, copied.size).await.unwrap();
    assert_eq!(&data[..], b"new-content");

    // 目标内容与源完全相同时，秒传不能误删目标自身。
    let same = vfs
        .create(root.inode, "same.txt", 0o644, 0, 0)
        .await
        .unwrap();
    vfs.write(same.inode, 0, b"new-content").await.unwrap();
    vfs.flush(same.inode, "test").await.unwrap();
    vfs.copy_file(
        source_node.inode,
        root.inode,
        "same.txt",
        true,
        None,
        "test",
    )
    .await
    .expect("同内容覆盖成功");
    let same_node = vfs.resolve_path("/local/same.txt").await.unwrap();
    let data = vfs.read(same_node.inode, 0, same_node.size).await.unwrap();
    assert_eq!(&data[..], b"new-content");
}

#[tokio::test]
async fn vfs_patch_writes_preserve_gaps_and_truncate() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, _db, _cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.unwrap();
    let file = vfs
        .create(root.inode, "patch.bin", 0o644, 0, 0)
        .await
        .unwrap();
    vfs.write(file.inode, 0, b"0123456789").await.unwrap();
    vfs.flush(file.inode, "test").await.unwrap();

    // 非连续随机写：中间的空洞必须保留原文件内容，不能把后段数据前移。
    vfs.write(file.inode, 3, b"XY").await.unwrap();
    // 覆盖已有脏段的局部区间，验证覆盖后脏段被正确拆分。
    vfs.write(file.inode, 3, b"Q").await.unwrap();
    vfs.write(file.inode, 8, b"Z").await.unwrap();
    assert_eq!(vfs.memory_used().await, 3, "脏段内存统计应与实际字节数一致");
    let pending = vfs.read(file.inode, 0, 10).await.unwrap();
    assert_eq!(&pending[..], b"012QY567Z9");
    vfs.flush(file.inode, "test").await.unwrap();
    assert_eq!(vfs.memory_used().await, 0, "flush 后应释放写缓冲配额");
    let node = vfs.resolve_path("/local/patch.bin").await.unwrap();
    let data = vfs.read(node.inode, 0, node.size).await.unwrap();
    assert_eq!(&data[..], b"012QY567Z9");

    // 截断到更短长度后，云端内容也只能保留前缀。
    vfs.truncate(node.inode, 5).await.unwrap();
    vfs.flush(node.inode, "test").await.unwrap();
    let truncated = vfs.resolve_path("/local/patch.bin").await.unwrap();
    assert_eq!(truncated.size, 5);
    let data = vfs.read(truncated.inode, 0, 10).await.unwrap();
    assert_eq!(&data[..], b"012QY");
}

#[tokio::test]
async fn cross_cloud_copy_task_completes() {
    let dir = TempDir::new().unwrap();
    let (vfs, _storages, db, cfg) = build_vfs(dir.path(), None, vec![]).await;
    let root = vfs.resolve_path("/local").await.unwrap();
    let file = vfs
        .create(root.inode, "source.bin", 0o644, 0, 0)
        .await
        .unwrap();
    let payload: Vec<u8> = (0..200_000u32).map(|value| (value % 251) as u8).collect();
    vfs.write(file.inode, 0, &payload).await.unwrap();
    vfs.flush(file.inode, "test").await.unwrap();
    let folder = vfs
        .mkdir(root.inode, "dest", 0o755, 0, 0, "test")
        .await
        .unwrap();

    let tasks = TaskManager::new(vfs.clone(), db.clone(), cfg.clone());
    tasks.recover().await.unwrap();
    let task = tasks
        .create_copy("/local/source.bin", "/local/dest", false)
        .await
        .expect("创建复制任务");
    let mut status = String::new();
    for _ in 0..200 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let current = tasks.get(&task.id).await.unwrap();
        status = current.status.clone();
        if status == "done" || status == "failed" {
            break;
        }
    }
    assert_eq!(status, "done", "复制任务应完成，实际状态 {status}");
    let copied = vfs.resolve_path("/local/dest/source.bin").await.unwrap();
    assert_eq!(copied.size, payload.len() as u64);
    let data = vfs.read(copied.inode, 0, copied.size).await.unwrap();
    assert_eq!(&data[..], &payload[..]);
    let _ = folder;
}
