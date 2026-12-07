//! 首次启动初始化向导。
//!
//! 当默认配置路径下的 `config.toml` 不存在，或存在但没有填写存储路径 / 管理员凭据
//! （或仍在用默认密码 `admin`）时，先在本机起一个只提供初始化页面的轻量服务。
//! 用户提交后把存储路径、挂载点、管理员账号密码写回 `config.toml`，随后关闭向导
//! 监听并交还给正式服务，整个过程不需要手工编辑配置文件。

use crate::config::AppConfig;
use crate::utils::error::{FluxError, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

const SETUP_PAGE: &str = include_str!("../../assets/setup.html");

/// 初始化探测结果。
#[derive(Debug, Clone, Default, Serialize)]
pub struct Probe {
    pub needed: bool,
    pub exists: bool,
    pub reasons: Vec<String>,
}

/// 判断默认配置是否已经完成初始化。
///
/// 只看原始 TOML 文本，不看 `AppConfig`：`normalize()` 会把空账号密码补成
/// `admin/admin`，用内存配置判断会永远认为“已配置”。
pub fn probe(path: &Path) -> Probe {
    let exists = path.exists();
    if !exists {
        return Probe {
            needed: true,
            exists: false,
            reasons: vec!["默认配置路径下还没有 config.toml".into()],
        };
    }
    let mut reasons = Vec::new();
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            reasons.push(format!("读取配置文件失败: {err}"));
            return Probe {
                needed: true,
                exists,
                reasons,
            };
        }
    };
    let doc: toml::Value = match toml::from_str(&text) {
        Ok(doc) => doc,
        Err(err) => {
            // 手写配置格式有误时不覆盖，交给启动流程报错，避免吞掉用户内容。
            reasons.push(format!("配置文件格式有误: {err}"));
            return Probe {
                needed: false,
                exists,
                reasons,
            };
        }
    };
    let username = doc
        .get("admin")
        .and_then(|admin| admin.get("username"))
        .and_then(toml::Value::as_str)
        .unwrap_or("")
        .trim();
    let password = doc
        .get("admin")
        .and_then(|admin| admin.get("password"))
        .and_then(toml::Value::as_str)
        .unwrap_or("");
    let data_dir = doc
        .get("server")
        .and_then(|server| server.get("data_dir"))
        .and_then(toml::Value::as_str)
        .unwrap_or("")
        .trim();

    if username.is_empty() || password.trim().is_empty() {
        reasons.push("管理员账号或密码为空".into());
    } else if password == "admin" {
        reasons.push("管理员仍在使用默认密码 admin".into());
    }
    if data_dir.is_empty() {
        reasons.push("未配置数据存储路径 server.data_dir".into());
    }
    Probe {
        needed: !reasons.is_empty(),
        exists,
        reasons,
    }
}

/// 向导默认值。
#[derive(Debug, Clone, Serialize)]
pub struct Defaults {
    pub data_dir: String,
    pub mount_path: String,
    pub username: String,
}

#[derive(Debug, Deserialize)]
pub struct SubmitInput {
    pub data_dir: String,
    #[serde(default)]
    pub mount_path: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub confirm_password: Option<String>,
}

struct SetupState {
    config_path: PathBuf,
    probe: Probe,
    defaults: Defaults,
    done: Mutex<Option<oneshot::Sender<AppConfig>>>,
}

/// 启动初始化向导，返回写入后的正式配置。
pub async fn run(cfg: AppConfig, config_path: PathBuf, probe: Probe) -> Result<AppConfig> {
    let defaults = suggest(&cfg, probe.exists);
    let addr = format!("{}:{}", cfg.server.listen, cfg.server.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|err| FluxError::Config(format!("无法在 {addr} 启动初始化向导: {err}")))?;
    let local = listener.local_addr().ok().map(|addr| addr.to_string());
    tracing::warn!("尚未完成初始化：{}", probe.reasons.join("；"));
    tracing::warn!(
        "请在浏览器打开 {} 完成初始化，保存后将写入 {}",
        display_addr(&cfg, local.as_deref()),
        config_path.display()
    );

    let (done_tx, done_rx) = oneshot::channel();
    let state = Arc::new(SetupState {
        config_path,
        probe,
        defaults,
        done: Mutex::new(Some(done_tx)),
    });
    let app = Router::new()
        .route("/", get(page))
        .route("/setup", get(page))
        .route("/api/setup/status", get(status))
        .route("/api/setup/bootstrap", post(bootstrap))
        .fallback(get(page))
        .with_state(state);

    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::error!("初始化向导服务异常: {err}");
        }
    });

    let cfg = match done_rx.await {
        Ok(cfg) => cfg,
        Err(_) => {
            handle.abort();
            let _ = handle.await;
            return Err(FluxError::Internal(
                "初始化向导已中断，请在浏览器重新提交".into(),
            ));
        }
    };
    // 直接中止向导任务，确保监听端口立即释放，正式服务才能接管同一端口。
    // 提交响应在此之前已经发出，浏览器不会看到连接被重置。
    handle.abort();
    let _ = handle.await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    tracing::info!("初始化完成，正在以新配置启动正式服务");
    Ok(cfg)
}

async fn page() -> Response {
    Html(SETUP_PAGE).into_response()
}

async fn status(State(state): State<Arc<SetupState>>) -> Json<Value> {
    ok_json(json!({
        "needed": state.probe.needed,
        "reasons": state.probe.reasons,
        "config_exists": state.probe.exists,
        "config_path": state.config_path.to_string_lossy(),
        "platform": std::env::consts::OS,
        "defaults": state.defaults,
    }))
}

async fn bootstrap(
    State(state): State<Arc<SetupState>>,
    Json(input): Json<SubmitInput>,
) -> Response {
    match apply(&state, &input).await {
        Ok(cfg) => {
            if let Ok(mut done) = state.done.lock() {
                if let Some(tx) = done.take() {
                    let _ = tx.send(cfg);
                }
            }
            // 先把响应发回浏览器，再关闭向导监听，避免页面看到连接被重置。
            tokio::time::sleep(Duration::from_millis(400)).await;
            ok_json(json!({ "restarting": true })).into_response()
        }
        Err(err) => {
            let code = err.status_code();
            let message = err.to_string();
            (
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
                Json(json!({ "code": code, "message": message, "data": null })),
            )
                .into_response()
        }
    }
}

async fn apply(state: &SetupState, input: &SubmitInput) -> Result<AppConfig> {
    let data_dir = input.data_dir.trim().to_string();
    if data_dir.is_empty() {
        return Err(FluxError::Invalid("存储路径不能为空".into()));
    }
    let dir = PathBuf::from(&data_dir);
    if !dir.is_absolute() {
        return Err(FluxError::Invalid(
            "存储路径必须是绝对路径，例如 /vol1/fluxdrive 或 D:\\FluxDrive".into(),
        ));
    }
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|err| FluxError::Invalid(format!("无法创建存储目录 {}: {err}", dir.display())))?;
    let write_probe = dir.join(".fluxdrive-write-test");
    tokio::fs::write(&write_probe, b"fluxdrive")
        .await
        .map_err(|err| FluxError::Invalid(format!("存储目录不可写 {}: {err}", dir.display())))?;
    let _ = tokio::fs::remove_file(&write_probe).await;

    let mount_raw = input.mount_path.trim().to_string();
    let mount = if mount_raw.is_empty() {
        default_mount(&data_dir)
    } else {
        mount_raw
    };
    if !Path::new(&mount).is_absolute() {
        return Err(FluxError::Invalid(
            "默认挂载点必须是绝对路径，例如 /vol1/fluxdrive/CloudNAS".into(),
        ));
    }
    // 挂载点只做路径校验，不在向导里强制创建：已有部署可能把挂载点放在
    // 只有 root 才能创建的目录，等真正启用 FUSE 时再由服务处理。

    let username = input.username.trim().to_string();
    if username.is_empty() {
        return Err(FluxError::Invalid("管理员账号不能为空".into()));
    }
    if username.chars().count() > 32
        || !username
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(FluxError::Invalid(
            "管理员账号只能包含字母、数字、点、下划线或短横线，且不超过 32 个字符".into(),
        ));
    }

    let password = input.password.clone();
    if password.trim().is_empty() {
        return Err(FluxError::Invalid("管理员密码不能为空".into()));
    }
    if password.chars().count() < 6 {
        return Err(FluxError::Invalid("管理员密码至少 6 个字符".into()));
    }
    if password == "admin" {
        return Err(FluxError::Invalid(
            "不能继续使用默认密码 admin，请换一个更安全的密码".into(),
        ));
    }
    if let Some(confirm) = &input.confirm_password {
        if confirm != &password {
            return Err(FluxError::Invalid("两次输入的密码不一致".into()));
        }
    }

    write_config(&state.config_path, &data_dir, &mount, &username, &password)?;
    AppConfig::load(&state.config_path)
}

/// 把初始化结果合入现有 `config.toml`：只改存储路径、挂载点与管理员凭据，
/// 其余手工写过的配置项保持原样。
fn write_config(
    path: &Path,
    data_dir: &str,
    mount: &str,
    username: &str,
    password: &str,
) -> Result<()> {
    let mut doc: toml::Table = if path.exists() {
        let text = std::fs::read_to_string(path)?;
        toml::from_str(&text).map_err(|err| {
            FluxError::Config(format!(
                "现有配置文件 {} 无法解析，已停止覆盖: {err}",
                path.display()
            ))
        })?
    } else {
        toml::Table::new()
    };

    {
        let server = table_mut(&mut doc, "server");
        server.insert(
            "data_dir".to_string(),
            toml::Value::String(data_dir.to_string()),
        );
        server
            .entry("listen".to_string())
            .or_insert_with(|| toml::Value::String("0.0.0.0".into()));
        server
            .entry("port".to_string())
            .or_insert_with(|| toml::Value::Integer(19798));
    }
    {
        let admin = table_mut(&mut doc, "admin");
        admin.insert(
            "username".to_string(),
            toml::Value::String(username.to_string()),
        );
        admin.insert(
            "password".to_string(),
            toml::Value::String(password.to_string()),
        );
    }
    {
        let mount_table = table_mut(&mut doc, "mount");
        mount_table.insert("path".to_string(), toml::Value::String(mount.to_string()));
        // 新配置默认自动挂载；已有配置保留用户显式写入的值。
        mount_table
            .entry("auto_mount".to_string())
            .or_insert(toml::Value::Boolean(true));
    }

    let body = toml::to_string_pretty(&doc)
        .map_err(|err| FluxError::Config(format!("生成配置失败: {err}")))?;
    let text = format!(
        "# FluxDrive 配置\n# 由首次启动初始化向导写入；后续可直接修改本文件，重启生效。\n\n{body}"
    );

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // 某些文件系统不支持覆盖式 rename，退化为直接写入。
            std::fs::write(path, text.as_bytes())?;
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
    }
}

fn table_mut<'a>(doc: &'a mut toml::Table, key: &str) -> &'a mut toml::Table {
    let value = doc
        .entry(key.to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !value.is_table() {
        *value = toml::Value::Table(toml::Table::new());
    }
    value.as_table_mut().expect("刚写入的一定是表")
}

fn ok_json(data: Value) -> Json<Value> {
    Json(json!({ "code": 0, "message": "ok", "data": data }))
}

fn suggest(cfg: &AppConfig, config_exists: bool) -> Defaults {
    let data_dir = absolute(&cfg.data_dir())
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(default_data_dir);
    // 配置文件缺失时 cfg 里的 /CloudNAS 只是内置默认值，不是用户配置；
    // 直接采用它可能指向没有写权限的系统目录，因此回退到数据目录下。
    let mount_path = if config_exists && Path::new(&cfg.mount.path).is_absolute() {
        cfg.mount.path.clone()
    } else {
        default_mount(&data_dir)
    };
    Defaults {
        data_dir,
        mount_path,
        username: if cfg.admin.username.trim().is_empty() {
            "admin".into()
        } else {
            cfg.admin.username.trim().to_string()
        },
    }
}

fn default_data_dir() -> String {
    std::env::current_dir()
        .map(|cwd| cwd.join("data").to_string_lossy().to_string())
        .unwrap_or_else(|_| "./data".into())
}

fn absolute(path: &Path) -> Option<PathBuf> {
    // std::path::absolute 会把相对路径按当前目录转成绝对路径，并去掉多余的 ./。
    std::path::absolute(path).ok()
}

fn default_mount(data_dir: &str) -> String {
    PathBuf::from(data_dir)
        .join("CloudNAS")
        .to_string_lossy()
        .to_string()
}

fn display_addr(cfg: &AppConfig, local: Option<&str>) -> String {
    if let Some(local) = local {
        let host = if local.starts_with("0.0.0.0:") || local.starts_with("[::]:") {
            local
                .rsplit_once(':')
                .map(|(_, port)| format!("127.0.0.1:{port}"))
                .unwrap_or_else(|| local.to_string())
        } else {
            local.to_string()
        };
        return format!("http://{host}/setup");
    }
    format!("http://127.0.0.1:{}/setup", cfg.server.port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp(dir: &tempfile::TempDir, text: &str) -> PathBuf {
        let path = dir.path().join("config.toml");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        path
    }

    #[test]
    fn missing_config_requires_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let probe = probe(&path);
        assert!(probe.needed);
        assert!(!probe.exists);
    }

    #[test]
    fn default_admin_password_requires_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(
            &dir,
            "[server]\ndata_dir = \"/vol1/flux\"\n\n[admin]\nusername = \"admin\"\npassword = \"admin\"\n",
        );
        let probe = probe(&path);
        assert!(probe.needed);
        assert!(probe.reasons.iter().any(|reason| reason.contains("admin")));
    }

    #[test]
    fn configured_file_skips_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(
            &dir,
            "[server]\ndata_dir = \"/vol1/flux\"\n\n[admin]\nusername = \"ops\"\npassword = \"s3cret-pass\"\n",
        );
        let probe = probe(&path);
        assert!(!probe.needed, "{:?}", probe.reasons);
    }

    #[test]
    fn empty_credentials_require_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(
            &dir,
            "[server]\ndata_dir = \"/vol1/flux\"\n\n[admin]\nusername = \"\"\npassword = \"\"\n",
        );
        assert!(probe(&path).needed);
    }

    #[test]
    fn missing_data_dir_requires_setup() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(
            &dir,
            "[admin]\nusername = \"ops\"\npassword = \"s3cret-pass\"\n",
        );
        assert!(probe(&path).needed);
    }

    #[test]
    fn broken_toml_is_left_to_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(&dir, "[server\nport = 1");
        let probe = probe(&path);
        assert!(!probe.needed, "格式错误不应触发覆盖");
    }

    #[test]
    fn writes_credentials_and_keeps_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_temp(
            &dir,
            "[server]\nport = 20000\nlisten = \"127.0.0.1\"\n\n[webdav]\nenable = true\n",
        );
        let data = dir.path().join("data");
        let data_str = data.to_string_lossy().to_string();
        write_config(
            &path,
            &data_str,
            "/vol1/flux/CloudNAS",
            "ops",
            "s3cret-pass",
        )
        .unwrap();
        let cfg = AppConfig::load(&path).unwrap();
        assert_eq!(cfg.admin.username, "ops");
        assert_eq!(cfg.admin.password, "s3cret-pass");
        assert_eq!(cfg.server.port, 20000, "原有端口应保留");
        assert_eq!(cfg.server.data_dir, data);
        assert!(cfg.webdav.enable, "原有 WebDAV 开关应保留");
        assert_eq!(cfg.mount.path, "/vol1/flux/CloudNAS");
    }

    #[test]
    fn new_config_gets_sane_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let data = dir.path().join("data");
        let data_str = data.to_string_lossy().to_string();
        write_config(
            &path,
            &data_str,
            "/vol1/flux/CloudNAS",
            "admin2",
            "another-pass",
        )
        .unwrap();
        assert!(path.exists());
        let cfg = AppConfig::load(&path).unwrap();
        assert_eq!(cfg.server.port, 19798);
        assert_eq!(cfg.server.listen, "0.0.0.0");
    }

    #[test]
    fn creates_parent_directory_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        write_config(
            &path,
            "/tmp/fluxdata",
            "/tmp/fluxdata/CloudNAS",
            "ops",
            "123456",
        )
        .unwrap();
        assert!(path.exists());
    }
}
