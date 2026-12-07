//! 命令行入口。

use crate::config::AppConfig;
use crate::utils::error::{FluxError, Result};
use clap::Parser;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "flux_drive2",
    version,
    about = "FluxDrive —— 将多云盘聚合为本地文件系统（FUSE / WebDAV / 管理后台）"
)]
struct Cli {
    /// 配置文件路径（默认 ./config.toml；首次启动会通过网页向导自动生成）
    #[arg(short, long, value_name = "FILE", default_value_os_t = default_config_path())]
    config: PathBuf,
    /// 生成配置文件后退出
    #[arg(long)]
    init_config: bool,
    /// 覆盖已存在的配置文件
    #[arg(long)]
    force: bool,
    /// 仅校验配置后退出
    #[arg(long)]
    check_config: bool,
    /// 后台运行（Unix 双 fork；Windows 使用分离进程）
    #[arg(short, long)]
    daemon: bool,
    /// 覆盖监听地址
    #[arg(long)]
    listen: Option<String>,
    /// 覆盖监听端口
    #[arg(long)]
    port: Option<u16>,
    /// 覆盖数据目录
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// 覆盖日志级别
    #[arg(long)]
    log_level: Option<String>,
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    match run_inner(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("启动失败: {err}");
            ExitCode::FAILURE
        }
    }
}

/// 默认配置路径：优先 `FLUX_CONFIG`，否则工作目录下的 config.toml。
///
/// fnOS 由启动脚本显式传 `--config "$TRIM_PKGETC/config.toml"`，
/// 因此这里的“默认路径”在应用商店安装场景下就是应用自己的 etc 目录。
/// 命令行覆盖项。初始化向导会把正式配置重新从 config.toml 载入，
/// 因此这些只在内存里生效的覆盖需要在向导结束后重新应用一次。
struct Overrides {
    listen: Option<String>,
    port: Option<u16>,
    data_dir: Option<PathBuf>,
    log_level: Option<String>,
}

fn apply_overrides(cfg: &mut AppConfig, overrides: &Overrides) {
    if let Some(listen) = &overrides.listen {
        cfg.server.listen = listen.clone();
    }
    if let Some(port) = overrides.port {
        cfg.server.port = port;
    }
    if let Some(data_dir) = &overrides.data_dir {
        cfg.server.data_dir = data_dir.clone();
    }
    if let Some(level) = &overrides.log_level {
        cfg.logging.level = level.clone();
    }
}

fn default_config_path() -> PathBuf {
    if let Ok(value) = std::env::var("FLUX_CONFIG") {
        if !value.trim().is_empty() {
            return PathBuf::from(value);
        }
    }
    PathBuf::from("config.toml")
}

fn run_inner(cli: Cli) -> Result<()> {
    let config_path = cli.config.clone();
    if cli.init_config {
        if config_path.exists() && !cli.force {
            return Err(FluxError::Config(format!(
                "配置文件已存在: {}（如需覆盖请加 --force）",
                config_path.display()
            )));
        }
        let mut cfg = AppConfig::default();
        // 生成的配置刻意留空账号密码，首次启动会进入网页初始化向导，
        // 由向导写入真实存储路径与管理员凭据。
        cfg.admin.username = String::new();
        cfg.admin.password = String::new();
        if let Some(parent) = config_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(&config_path, cfg.to_toml()?)?;
        println!("已生成配置文件 {}", config_path.display());
        println!("首次启动请打开管理后台页面完成初始化（设置存储路径与管理员账号密码）。");
        return Ok(());
    }

    let probe = crate::server::bootstrap::probe(&config_path);
    let mut cfg = if config_path.exists() {
        AppConfig::load(&config_path)?
    } else {
        AppConfig::load_or_default(&config_path)?
    };
    cfg.apply_env();
    let overrides = Overrides {
        listen: cli.listen.clone(),
        port: cli.port,
        data_dir: cli.data_dir.clone(),
        log_level: cli.log_level.clone(),
    };
    apply_overrides(&mut cfg, &overrides);
    cfg.validate()?;

    if cli.check_config {
        println!("配置有效: {}", config_path.display());
        for warning in cfg.warnings() {
            println!("警告: {warning}");
        }
        for reason in &probe.reasons {
            println!("待初始化: {reason}");
        }
        return Ok(());
    }

    if cli.daemon {
        daemonize(&cfg)?;
    }
    init_logging(&cfg)?;

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    if let Some(threads) = cfg.server.worker_threads {
        if threads > 0 {
            builder.worker_threads(threads);
        }
    }
    let runtime = builder
        .build()
        .map_err(|err| FluxError::Internal(format!("创建运行时失败: {err}")))?;

    if probe.needed {
        for reason in &probe.reasons {
            tracing::warn!("需要首次初始化: {reason}");
        }
        let before = cfg.data_dir();
        cfg = runtime.block_on(crate::server::bootstrap::run(cfg, config_path, probe))?;
        apply_overrides(&mut cfg, &overrides);
        if cfg.data_dir() != before {
            tracing::warn!(
                "命令行 --data-dir 优先于初始化向导写入的路径，本次运行数据目录为 {}",
                cfg.data_dir().display()
            );
        }
        cfg.validate()?;
    }
    runtime.block_on(crate::server::run(cfg))
}

fn init_logging(cfg: &AppConfig) -> Result<()> {
    let level = cfg.logging.level.to_ascii_lowercase();
    let filter = EnvFilter::try_new(format!("{level},sqlx=warn,hyper=warn,h2=warn"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let ansi = cfg.logging.ansi;
    let json = cfg.logging.format.eq_ignore_ascii_case("json");
    let file = cfg.logging.file.clone();
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(ansi);
    if let Some(path) = file {
        if let Some(parent) = std::path::Path::new(&path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path_clone = path.clone();
        let make_writer = move || -> Box<dyn Write + Send> {
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path_clone)
            {
                Ok(file) => Box::new(file),
                Err(_) => Box::new(std::io::sink()),
            }
        };
        if json {
            builder
                .json()
                .with_writer(make_writer)
                .try_init()
                .map_err(|err| FluxError::Internal(format!("初始化日志失败: {err}")))?;
        } else {
            builder
                .with_writer(make_writer)
                .try_init()
                .map_err(|err| FluxError::Internal(format!("初始化日志失败: {err}")))?;
        }
        tracing::info!("日志写入 {}", path.display());
    } else if json {
        builder
            .json()
            .try_init()
            .map_err(|err| FluxError::Internal(format!("初始化日志失败: {err}")))?;
    } else {
        builder
            .try_init()
            .map_err(|err| FluxError::Internal(format!("初始化日志失败: {err}")))?;
    }
    Ok(())
}

#[cfg(unix)]
fn daemonize(cfg: &AppConfig) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let log_path = cfg.data_dir().join("flux.log");
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let devnull = std::fs::File::open("/dev/null")?;
    unsafe {
        // 不用 libc::daemon：macOS 的 libc 未导出该符号。
        let first = libc::fork();
        if first < 0 {
            return Err(FluxError::Internal("转入后台失败：fork 失败".into()));
        }
        if first > 0 {
            std::process::exit(0);
        }
        if libc::setsid() < 0 {
            return Err(FluxError::Internal("转入后台失败：setsid 失败".into()));
        }
        let second = libc::fork();
        if second < 0 {
            return Err(FluxError::Internal("转入后台失败：第二次 fork 失败".into()));
        }
        if second > 0 {
            std::process::exit(0);
        }
        libc::umask(0);
        let fd = log.as_raw_fd();
        libc::dup2(devnull.as_raw_fd(), libc::STDIN_FILENO);
        libc::dup2(fd, libc::STDOUT_FILENO);
        libc::dup2(fd, libc::STDERR_FILENO);
    }
    Ok(())
}

#[cfg(windows)]
fn daemonize(cfg: &AppConfig) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let log_path = cfg.data_dir().join("flux.log");
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let exe = std::env::current_exe()?;
    let args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|arg| arg != "--daemon" && arg != "-d")
        .collect();
    let mut command = Command::new(exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    let child = command.spawn()?;
    println!("FluxDrive 已转入后台运行，PID {}", child.id());
    println!("日志文件: {}", log_path.display());
    // Windows 没有 daemon() 的父进程自动退出语义，必须在这里结束父进程，
    // 否则父进程会继续初始化并占用同一监听端口。
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_argument_falls_back_to_default_path() {
        let cli = Cli::try_parse_from(["flux_drive2"]).unwrap();
        assert!(!cli.config.as_os_str().is_empty());
        let cli = Cli::try_parse_from(["flux_drive2", "--config", "my.toml"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("my.toml"));
    }
}
