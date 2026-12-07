//! 配置模型：TOML 加载、默认值、环境变量覆盖与校验。
//!
//! 新增配置项一律提供 `#[serde(default)]`，保证旧配置文件升级后仍可加载。

use crate::utils::error::{FluxError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub mount: MountConfig,
    pub webdav: WebDavConfig,
    pub admin: AdminConfig,
    pub cache: CacheConfig,
    pub performance: PerformanceConfig,
    pub logging: LoggingConfig,
    pub security: SecurityConfig,
    pub tasks: TaskConfig,
    #[serde(default)]
    pub storages: Vec<StorageConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub listen: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub temp_dir: Option<PathBuf>,
    pub public_url: Option<String>,
    /// 允许跨域访问管理 API 的来源，空表示仅同源。
    pub cors_origins: Vec<String>,
    /// 是否允许管理后台被 iframe 嵌入（fnOS 等内部面板需要开启）。
    pub iframe_embedding: bool,
    /// 允许嵌入的来源；为空且开启 iframe 时使用 `*`。
    pub frame_ancestors: Vec<String>,
    /// 并行工作线程数，None 表示按 CPU 核数自动决定。
    pub worker_threads: Option<usize>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0".into(),
            port: 19798,
            data_dir: PathBuf::from("./data"),
            temp_dir: None,
            public_url: None,
            cors_origins: Vec::new(),
            iframe_embedding: false,
            frame_ancestors: Vec::new(),
            worker_threads: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MountConfig {
    pub path: String,
    pub allow_other: bool,
    pub default_uid: u32,
    pub default_gid: u32,
    pub default_dir_mode: String,
    pub default_file_mode: String,
    pub kernel_cache: bool,
    pub auto_invalidate_data: bool,
    pub max_readahead: u32,
    pub auto_mount: bool,
    pub read_only: bool,
    pub attr_ttl_secs: u64,
    pub entry_ttl_secs: u64,
}

impl Default for MountConfig {
    fn default() -> Self {
        Self {
            path: "/CloudNAS".into(),
            allow_other: true,
            default_uid: 0,
            default_gid: 0,
            default_dir_mode: "0755".into(),
            default_file_mode: "0644".into(),
            kernel_cache: true,
            auto_invalidate_data: true,
            max_readahead: 131_072,
            auto_mount: false,
            read_only: false,
            attr_ttl_secs: 1,
            entry_ttl_secs: 1,
        }
    }
}

impl MountConfig {
    pub fn dir_mode(&self) -> u32 {
        parse_mode(&self.default_dir_mode).unwrap_or(0o755)
    }

    pub fn file_mode(&self) -> u32 {
        parse_mode(&self.default_file_mode).unwrap_or(0o644)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebDavConfig {
    pub enable: bool,
    /// None 表示与主服务共用端口。
    pub port: Option<u16>,
    pub path: String,
    pub enable_anonymous: bool,
    pub anonymous_read_only: bool,
    /// 匿名用户可见的 VFS 根目录，默认整个挂载树。
    pub anonymous_root: String,
    pub lock_timeout_secs: u64,
    pub max_depth_infinity_entries: usize,
}

impl Default for WebDavConfig {
    fn default() -> Self {
        Self {
            enable: false,
            port: None,
            path: "/dav".into(),
            enable_anonymous: false,
            anonymous_read_only: true,
            anonymous_root: "/".into(),
            lock_timeout_secs: 3600,
            max_depth_infinity_entries: 10_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminConfig {
    pub enable: bool,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub session_ttl_hours: u64,
    /// 每分钟允许的登录失败次数。
    pub login_rate_limit: u32,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            enable: true,
            port: 19798,
            username: "admin".into(),
            password: "admin".into(),
            session_ttl_hours: 24,
            login_rate_limit: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheConfig {
    pub meta_cache_size: u64,
    pub meta_cache_ttl: u64,
    pub enable_persistent_cache: bool,
    pub dir_preload: bool,
    pub preload_depth: u32,
    pub quota_ttl_secs: u64,
    pub event_retention: i64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            meta_cache_size: 10_000,
            meta_cache_ttl: 300,
            enable_persistent_cache: true,
            dir_preload: true,
            preload_depth: 10,
            quota_ttl_secs: 120,
            event_retention: 5_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceConfig {
    pub default_chunk_size: u64,
    pub min_chunk_size: u64,
    pub max_chunk_size: u64,
    pub max_concurrent_per_storage: u32,
    /// README 旧字段名为 max_buffer_memory（单位 MB），保留别名兼容。
    #[serde(alias = "max_buffer_memory")]
    pub max_buffer_memory_mb: u64,
    pub connect_timeout_secs: u64,
    pub request_timeout_secs: u64,
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    pub rate_limit_per_sec: u32,
    pub enable_readahead: bool,
    pub readahead_chunks: u32,
    pub stream_buffer_kb: usize,
    pub upload_part_size: u64,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            default_chunk_size: 4 * 1024 * 1024,
            min_chunk_size: 1024 * 1024,
            max_chunk_size: 16 * 1024 * 1024,
            max_concurrent_per_storage: 8,
            max_buffer_memory_mb: 512,
            connect_timeout_secs: 15,
            request_timeout_secs: 300,
            max_retries: 3,
            retry_base_delay_ms: 400,
            rate_limit_per_sec: 0,
            enable_readahead: true,
            readahead_chunks: 1,
            stream_buffer_kb: 1024,
            upload_part_size: 8 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    /// `text` 或 `json`。
    pub format: String,
    pub file: Option<PathBuf>,
    pub ansi: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: "text".into(),
            file: None,
            ansi: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    /// 是否默认给新接入的云盘启用文件名/内容加密。
    pub enabled: bool,
    /// 首次启动未配置时，会生成随机密码并以 0600 权限保存到数据目录。
    pub encrypt_password: Option<String>,
    /// 兼容旧配置：这些虚拟路径下的挂载点强制加密。
    pub encrypted_paths: Vec<String>,
    pub process_policy: ProcessPolicyConfig,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            encrypt_password: None,
            encrypted_paths: Vec::new(),
            process_policy: ProcessPolicyConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProcessPolicyConfig {
    /// `off` / `allow` / `deny`
    pub mode: String,
    /// 进程名（不含路径）或 PID 列表。
    pub processes: Vec<String>,
}

impl Default for ProcessPolicyConfig {
    fn default() -> Self {
        Self {
            mode: "off".into(),
            processes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskConfig {
    pub max_concurrent: u32,
    pub checkpoint_interval_secs: u64,
    pub keep_finished: i64,
}

impl Default for TaskConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 3,
            checkpoint_interval_secs: 2,
            keep_finished: 200,
        }
    }
}

/// `[[storages]]` 配置节：公共字段显式声明，云盘私有凭证放进 `options`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    #[serde(rename = "type")]
    pub provider: String,
    pub name: String,
    #[serde(default)]
    pub mount_path: Option<String>,
    /// 云盘内置目录，作为该挂载路径的根目录；"/" 表示云盘根目录。
    #[serde(default = "default_root_path")]
    pub root_path: String,
    /// 该挂载路径是否启用元数据缓存。
    #[serde(default = "default_true")]
    pub cache_enabled: bool,
    /// 是否对该挂载启用文件名/内容加密；未填写时遵循 security.enabled。
    #[serde(default)]
    pub encrypt_enabled: Option<bool>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub options: toml::Table,
}

fn default_root_path() -> String {
    "/".into()
}

fn default_true() -> bool {
    true
}

impl StorageConfig {
    pub fn mount_path(&self) -> String {
        self.mount_path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(normalize_mount_path)
            .unwrap_or_else(|| format!("/{}", slug(&self.name)))
    }

    pub fn root_path(&self) -> String {
        let path = self.root_path.trim();
        if path.is_empty() {
            "/".into()
        } else if path.starts_with('/') {
            normalize_mount_path(path)
        } else {
            normalize_mount_path(&format!("/{path}"))
        }
    }

    pub fn encrypt_enabled(&self, default_enabled: bool) -> bool {
        self.encrypt_enabled.unwrap_or(default_enabled)
    }
}

impl AppConfig {
    /// 读取配置文件；文件不存在时返回默认配置（由调用方决定是否落盘）。
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Err(FluxError::Config(format!(
                "配置文件不存在: {}（可使用 --init-config --config <路径> 生成）",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|err| FluxError::Config(format!("读取配置失败: {err}")))?;
        let mut cfg: AppConfig = toml::from_str(&text)?;
        cfg.apply_env();
        cfg.normalize();
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if path.exists() {
            Self::load(path)
        } else {
            let mut cfg = AppConfig::default();
            cfg.apply_env();
            cfg.normalize();
            cfg.validate()?;
            Ok(cfg)
        }
    }

    /// 环境变量覆盖，便于容器化部署。
    pub fn apply_env(&mut self) {
        if let Ok(v) = std::env::var("FLUX_LISTEN") {
            if !v.trim().is_empty() {
                self.server.listen = v;
            }
        }
        if let Ok(v) = std::env::var("FLUX_PORT") {
            if let Ok(port) = v.trim().parse::<u16>() {
                self.server.port = port;
                self.admin.port = port;
            }
        }
        if let Ok(v) = std::env::var("FLUX_DATA_DIR") {
            if !v.trim().is_empty() {
                self.server.data_dir = PathBuf::from(v);
            }
        }
        if let Ok(v) = std::env::var("FLUX_LOG_LEVEL") {
            if !v.trim().is_empty() {
                self.logging.level = v;
            }
        }
        if let Ok(v) = std::env::var("FLUX_ADMIN_PASSWORD") {
            if !v.trim().is_empty() {
                self.admin.password = v;
            }
        }
    }

    fn normalize(&mut self) {
        self.server.listen = self.server.listen.trim().to_string();
        if self.server.listen.is_empty() {
            self.server.listen = "0.0.0.0".into();
        }
        self.webdav.path = normalize_webdav_path(&self.webdav.path);
        self.mount.path = self.mount.path.trim_end_matches('/').to_string();
        if self.mount.path.is_empty() {
            self.mount.path = "/CloudNAS".into();
        }
        // 首次安装时即使配置文件里漏写 [admin] 或把账号密码留空，
        // 也必须生成一组可登录的默认凭据，否则管理后台永远无法进入。
        self.admin.username = self.admin.username.trim().to_string();
        if self.admin.username.is_empty() {
            self.admin.username = "admin".into();
        }
        if self.admin.password.is_empty() {
            self.admin.password = "admin".into();
        }
        for storage in &mut self.storages {
            storage.mount_path = Some(normalize_mount_path(&storage.mount_path()));
            storage.root_path = storage.root_path();
        }
        self.security.encrypted_paths = self
            .security
            .encrypted_paths
            .iter()
            .map(|p| normalize_mount_path(p))
            .collect();
        if self.admin.port == 0 {
            self.admin.port = self.server.port;
        }
    }

    /// 结构性校验，返回第一个错误。
    pub fn validate(&self) -> Result<()> {
        if self.server.port == 0 {
            return Err(FluxError::Config("server.port 不能为 0".into()));
        }
        for source in &self.server.frame_ancestors {
            let source = source.trim();
            if source.is_empty()
                || source
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch == ';' || ch == '"')
            {
                return Err(FluxError::Config(format!(
                    "server.frame_ancestors 包含无效来源: {source:?}"
                )));
            }
        }
        if let Some(port) = self.webdav.port {
            if port == 0 {
                return Err(FluxError::Config("webdav.port 不能为 0".into()));
            }
        }
        parse_mode(&self.mount.default_dir_mode).ok_or_else(|| {
            FluxError::Config("mount.default_dir_mode 必须是八进制权限，如 0755".into())
        })?;
        parse_mode(&self.mount.default_file_mode).ok_or_else(|| {
            FluxError::Config("mount.default_file_mode 必须是八进制权限，如 0644".into())
        })?;
        if self.performance.default_chunk_size < 64 * 1024 {
            return Err(FluxError::Config(
                "performance.default_chunk_size 不能小于 64KiB".into(),
            ));
        }
        if self.performance.min_chunk_size > self.performance.max_chunk_size {
            return Err(FluxError::Config(
                "performance.min_chunk_size 不能大于 max_chunk_size".into(),
            ));
        }
        if self.performance.default_chunk_size < self.performance.min_chunk_size
            || self.performance.default_chunk_size > self.performance.max_chunk_size
        {
            return Err(FluxError::Config(
                "performance.default_chunk_size 必须介于 min_chunk_size 与 max_chunk_size 之间"
                    .into(),
            ));
        }
        if self.performance.max_concurrent_per_storage == 0 {
            return Err(FluxError::Config(
                "performance.max_concurrent_per_storage 不能为 0".into(),
            ));
        }
        if self.performance.max_buffer_memory_mb < 8 {
            return Err(FluxError::Config(
                "performance.max_buffer_memory_mb 不能小于 8".into(),
            ));
        }
        if !["text", "json"].contains(&self.logging.format.as_str()) {
            return Err(FluxError::Config(
                "logging.format 仅支持 text 或 json".into(),
            ));
        }
        if !["off", "allow", "deny"].contains(&self.security.process_policy.mode.as_str()) {
            return Err(FluxError::Config(
                "security.process_policy.mode 仅支持 off/allow/deny".into(),
            ));
        }
        if !(1..=64).contains(&self.cache.preload_depth) {
            return Err(FluxError::Config(
                "cache.preload_depth 必须在 1 到 64 之间".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        let mut mount_paths: Vec<String> = Vec::new();
        for storage in &self.storages {
            let path = storage.mount_path();
            if path == "/" {
                return Err(FluxError::Config(format!(
                    "云盘「{}」的 mount_path 不能是根目录 /",
                    storage.name
                )));
            }
            let root_path = storage.root_path();
            if !root_path.starts_with('/') || root_path.split('/').any(|part| part == "..") {
                return Err(FluxError::Config(format!(
                    "云盘「{}」的 root_path 必须是云盘内的绝对路径，且不能包含 ..",
                    storage.name
                )));
            }
            if !seen.insert(path.clone()) {
                return Err(FluxError::Config(format!("存在重复的云盘挂载路径: {path}")));
            }
            if mount_paths.iter().any(|other| {
                other.starts_with(&format!("{path}/")) || path.starts_with(&format!("{other}/"))
            }) {
                return Err(FluxError::Config(format!(
                    "云盘挂载路径不能互相嵌套: {path}"
                )));
            }
            mount_paths.push(path);
        }
        if self.webdav.path == "/" {
            return Err(FluxError::Config(
                "webdav.path 不能是根路径 /（会与管理后台冲突）".into(),
            ));
        }
        Ok(())
    }

    /// 非致命提示，启动时输出到日志。
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.admin.password == "admin" {
            out.push(
                "管理后台仍在使用默认密码 admin，请尽快在配置文件中修改 admin.password".into(),
            );
        }
        if self.mount.allow_other && self.mount.default_uid == 0 {
            out.push(
                "mount.allow_other 已开启且默认 uid=0，请确认已启用 FUSE user_allow_other".into(),
            );
        }
        if !self.webdav.enable_anonymous && self.webdav.enable && self.webdav.port.is_none() {
            out.push("WebDAV 与后台共用端口，如需隔离可配置 webdav.port".into());
        }
        if !self.security.enabled {
            out.push(
                "文件名/内容加密默认已关闭：新接入云盘将以明文写入。已有加密云盘仍可读取，但不会自动解密。"
                    .into(),
            );
        }
        if self.cache.preload_depth > 20 {
            out.push(format!(
                "cache.preload_depth={} 层较大，首次目录同步可能产生较多云端请求；如非必要建议 10 层",
                self.cache.preload_depth
            ));
        }
        out
    }

    pub fn data_dir(&self) -> PathBuf {
        self.server.data_dir.clone()
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir().join("flux.db")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.server
            .temp_dir
            .clone()
            .unwrap_or_else(|| self.data_dir().join("temp"))
    }

    pub fn webdav_port(&self) -> u16 {
        self.webdav.port.unwrap_or(self.server.port)
    }

    pub fn max_buffer_bytes(&self) -> u64 {
        self.performance.max_buffer_memory_mb * 1024 * 1024
    }

    /// 是否允许匿名访问 WebDAV（配置 + 服务开关）。
    pub fn anonymous_dav(&self) -> bool {
        self.webdav.enable && self.webdav.enable_anonymous
    }

    /// 序列化为 TOML 文本，用于生成示例配置。
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self)
            .map_err(|err| FluxError::Config(format!("配置序列化失败: {err}")))
    }
}

/// 解析八进制权限字符串，`755` 与 `0755` 均可。
pub fn parse_mode(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let trimmed = trimmed.strip_prefix("0o").unwrap_or(trimmed);
    let mode = u32::from_str_radix(trimmed, 8).ok()?;
    if mode > 0o7777 {
        None
    } else {
        Some(mode)
    }
}

/// 生成 URL 友好的路径片段。
/// 把云盘名称转换成安全的挂载目录名：中文转拼音，其余字符转小写连字符。
pub fn slug(name: &str) -> String {
    use pinyin::ToPinyin;

    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            continue;
        }
        if ch.is_ascii_whitespace() || ch == '-' || ch == '_' {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            continue;
        }
        // 中文（含少量兼容汉字）转无声调拼音；非中文符号按分隔符处理。
        let single = ch.to_string();
        if let Some(pinyin) = single.as_str().to_pinyin().next().flatten() {
            out.push_str(pinyin.plain());
            continue;
        }
        if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "storage".into()
    } else {
        trimmed
    }
}

/// 规范化虚拟挂载路径：以 / 开头、无尾斜杠、折叠重复分隔符。
pub fn normalize_mount_path(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        "/".into()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn normalize_webdav_path(path: &str) -> String {
    let normalized = normalize_mount_path(path);
    if normalized == "/" {
        "/dav".into()
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = AppConfig::default();
        cfg.validate().unwrap();
        assert_eq!(cfg.mount.dir_mode(), 0o755);
        assert_eq!(cfg.mount.file_mode(), 0o644);
        assert_eq!(cfg.webdav_port(), 19798);
    }

    #[test]
    fn fills_first_login_admin_and_mount_defaults() {
        let mut cfg: AppConfig =
            toml::from_str("[admin]\nusername = \"  \"\npassword = \"\"\n\n[mount]\npath = \"\"\n")
                .unwrap();
        cfg.normalize();
        assert_eq!(cfg.admin.username, "admin");
        assert_eq!(cfg.admin.password, "admin");
        assert_eq!(cfg.mount.path, "/CloudNAS");
    }

    #[test]
    fn parses_modes() {
        assert_eq!(parse_mode("0755"), Some(0o755));
        assert_eq!(parse_mode("755"), Some(0o755));
        assert_eq!(parse_mode("0o644"), Some(0o644));
        assert_eq!(parse_mode("abc"), None);
        assert_eq!(parse_mode("9999"), None);
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(normalize_mount_path("aliyun/"), "/aliyun");
        assert_eq!(normalize_mount_path("//a//b/"), "/a/b");
        assert_eq!(normalize_mount_path(""), "/");
    }

    #[test]
    fn secure_defaults_match_product_requirements() {
        let cfg = AppConfig::default();
        assert!(cfg.security.enabled, "文件名/内容加密默认开启");
        assert!(
            cfg.security.encrypt_password.is_none(),
            "首次启动自动生成密码"
        );
        assert_eq!(cfg.cache.preload_depth, 10, "目录预加载默认 10 层");
        assert!(!cfg.webdav.enable, "WebDAV 默认关闭");
        assert_eq!(cfg.mount.path, "/CloudNAS");
    }

    #[test]
    fn slug_uses_pinyin_and_handles_specials() {
        assert_eq!(slug("阿里云盘"), "aliyunpan");
        assert_eq!(slug("我的 云盘"), "wode-yunpan");
        assert_eq!(slug("My Drive_01"), "my-drive-01");
        assert_eq!(slug("!!! ???"), "storage");
        assert_eq!(slug(""), "storage");
    }

    #[test]
    fn storage_config_separates_mount_and_root_paths() {
        let storage: StorageConfig = toml::from_str(
            "type = \"local\"\nname = \"本地\"\nmount_path = \"/local\"\nroot_path = \"电影/收藏/\"\n",
        )
        .unwrap();
        let mut cfg = AppConfig::default();
        cfg.storages.push(storage);
        cfg.normalize();
        assert_eq!(cfg.storages[0].mount_path(), "/local");
        assert_eq!(cfg.storages[0].root_path(), "/电影/收藏");
    }

    #[test]
    fn rejects_invalid_preload_depth() {
        let mut cfg = AppConfig::default();
        cfg.cache.preload_depth = 0;
        assert!(cfg.validate().is_err());
        cfg.cache.preload_depth = 65;
        assert!(cfg.validate().is_err());
        cfg.cache.preload_depth = 64;
        cfg.validate().unwrap();
    }

    #[test]
    fn accepts_readme_performance_alias() {
        let cfg: AppConfig = toml::from_str("[performance]\nmax_buffer_memory = 768\n").unwrap();
        assert_eq!(cfg.performance.max_buffer_memory_mb, 768);
        // 新字段名同样可用。
        let cfg: AppConfig = toml::from_str("[performance]\nmax_buffer_memory_mb = 640\n").unwrap();
        assert_eq!(cfg.performance.max_buffer_memory_mb, 640);
    }

    #[test]
    fn roundtrips_toml() {
        let mut cfg = AppConfig::default();
        cfg.storages.push(StorageConfig {
            provider: "local".into(),
            name: "本地".into(),
            mount_path: Some("/local".into()),
            root_path: "/".into(),
            cache_enabled: true,
            encrypt_enabled: None,
            enabled: true,
            options: toml::Table::new(),
        });
        let text = cfg.to_toml().unwrap();
        let parsed: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.storages.len(), 1);
        assert_eq!(parsed.storages[0].mount_path(), "/local");
    }

    #[test]
    fn rejects_duplicate_mount_paths() {
        let mut cfg = AppConfig::default();
        for _ in 0..2 {
            cfg.storages.push(StorageConfig {
                provider: "local".into(),
                name: "本地".into(),
                mount_path: Some("/local".into()),
                root_path: "/".into(),
                cache_enabled: true,
                encrypt_enabled: None,
                enabled: true,
                options: toml::Table::new(),
            });
        }
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn validates_iframe_sources() {
        let mut cfg = AppConfig::default();
        cfg.server.iframe_embedding = true;
        cfg.server.frame_ancestors = vec!["https://nas.example.com".into(), "*".into()];
        cfg.validate().unwrap();
        cfg.server.frame_ancestors = vec!["https://nas.example.com; script-src *".into()];
        assert!(cfg.validate().is_err());
    }
}
