//! 真实 S3 兼容端点联调测试（默认忽略）。
//!
//! 启动任意 S3 兼容服务后执行：
//! `$env:FLUX_S3_TEST_ENDPOINT="http://127.0.0.1:19000"; cargo test --test s3_live -- --ignored`
//! 需要预先存在 bucket，并通过 FLUX_S3_TEST_BUCKET / ACCESS_KEY / SECRET_KEY 覆盖默认值。

use bytes::Bytes;
use flux_drive2::config::PerformanceConfig;
use flux_drive2::storage::s3::S3Provider;
use flux_drive2::storage::traits::StorageProvider;
use flux_drive2::utils::http_client::HttpClient;

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

#[tokio::test]
#[ignore = "需要外部 S3 兼容服务；设置 FLUX_S3_TEST_ENDPOINT 后手动运行"]
async fn live_s3_roundtrip_and_multipart() {
    let Ok(endpoint) = std::env::var("FLUX_S3_TEST_ENDPOINT") else {
        eprintln!("跳过：未设置 FLUX_S3_TEST_ENDPOINT");
        return;
    };
    let bucket = env_or("FLUX_S3_TEST_BUCKET", "bucket");
    let access_key = env_or("FLUX_S3_TEST_ACCESS_KEY", "FLUXACCESS");
    let secret_key = env_or("FLUX_S3_TEST_SECRET_KEY", "FLUXSECRET");
    let prefix = env_or("FLUX_S3_TEST_PREFIX", "flux-live");
    let http = HttpClient::new(&PerformanceConfig::default(), 0).unwrap();
    let provider = S3Provider::new(
        "s3-live",
        &serde_json::json!({
            "endpoint": endpoint,
            "bucket": bucket,
            "region": "us-east-1",
            "access_key": access_key,
            "secret_key": secret_key,
            "prefix": prefix,
            "path_style": true
        }),
        http,
    )
    .unwrap();

    // 从干净前缀开始。
    if provider.get_meta("/docs").await.is_ok() {
        provider.delete("/docs").await.unwrap();
    }

    provider.create_dir("/", "docs").await.unwrap();
    let root = provider.list_dir("/").await.unwrap();
    assert!(root
        .iter()
        .any(|entry| entry.name == "docs" && entry.is_dir));

    let payload = Bytes::from_static(b"hello from real s3 range");
    let meta = provider
        .upload_file(
            "/docs",
            "hello.txt",
            payload.len() as u64,
            Box::new(std::io::Cursor::new(payload.to_vec())),
        )
        .await
        .unwrap();
    assert_eq!(meta.size, payload.len() as u64);
    let ranged = provider.read_range("/docs/hello.txt", 6, 4).await.unwrap();
    assert_eq!(&ranged[..], b"from");

    let copied = provider
        .copy_file("/docs/hello.txt", "/docs", Some("copy.txt"))
        .await
        .unwrap();
    assert_eq!(copied.name, "copy.txt");
    let moved = provider
        .move_file("/docs/copy.txt", "/docs", Some("moved.txt"))
        .await
        .unwrap();
    assert_eq!(moved.name, "moved.txt");
    assert!(provider.get_meta("/docs/copy.txt").await.is_err());

    let size = 17 * 1024 * 1024 + 7;
    let large = (0..size)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let large_meta = provider
        .upload_file(
            "/docs",
            "large.bin",
            size as u64,
            Box::new(std::io::Cursor::new(large.clone())),
        )
        .await
        .unwrap();
    assert_eq!(large_meta.size, size as u64);
    let tail = provider
        .read_range("/docs/large.bin", size as u64 - 8, 8)
        .await
        .unwrap();
    assert_eq!(&tail[..], &large[size - 8..]);

    provider.delete("/docs").await.unwrap();
    assert!(provider.get_meta("/docs").await.is_err());
}
