//! flux_drive2 — 多云统一虚拟文件系统。
//!
//! 库入口：把配置、云盘适配、VFS 核心、协议出口与管理后台组装成一个可运行的服务。

pub mod cli;
pub mod config;
pub mod core;
pub mod protocols;
pub mod server;
pub mod storage;
pub mod utils;

/// 全局版本信息，仪表盘与 CLI 共用。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
