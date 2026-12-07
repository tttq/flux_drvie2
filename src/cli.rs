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
    /// 配置文件路径（必填；可先用 --init-config 生成）
    #[arg(short, long, value_name = "FILE")]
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

fn run_inner(cli: Cli) -> Result<()> {
    if cli.init_config {
        if cli.config.exists() && !cli.force {
            return Err(FluxError::Config(format!(
                "配置文件已存在: {}（如需覆盖请加 --force）",
                cli.config.display()
            )));
        }
        let cfg = AppConfig::default();
        if let Some(parent) = cli.config.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(&cli.config, cfg.to_toml()?)?;
        println!("已生成配置文件 {}", cli.config.display());
        return Ok(());
    }

    let mut cfg = AppConfig::load(&cli.config)?;
    cfg.apply_env();
    if let Some(listen) = cli.listen {
        cfg.server.listen = listen;
    }
    if let Some(port) = cli.port {
        cfg.server.port = port;
    }
    if let Some(data_dir) = cli.data_dir {
        cfg.server.data_dir = data_dir;
    }
    if let Some(level) = cli.log_level {
        cfg.logging.level = level;
    }
    cfg.validate()?;

    if cli.check_config {
        println!("配置有效: {}", cli.config.display());
        for warning in cfg.warnings() {
            println!("警告: {warning}");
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
    fn config_argument_is_required() {
        assert!(Cli::try_parse_from(["flux_drive2"]).is_err());
        let cli = Cli::try_parse_from(["flux_drive2", "--config", "my.toml"]).unwrap();
        assert_eq!(cli.config, PathBuf::from("my.toml"));
    }
}
