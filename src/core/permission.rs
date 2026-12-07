//! POSIX 权限校验与进程级访问控制。

use crate::config::ProcessPolicyConfig;
use crate::utils::error::{FluxError, Result};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PosixAttr {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub nlink: u32,
}

impl Default for PosixAttr {
    fn default() -> Self {
        Self {
            uid: 0,
            gid: 0,
            mode: 0o644,
            nlink: 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyMode {
    Off,
    Allow,
    Deny,
}

#[derive(Debug, Clone)]
pub struct ProcessPolicy {
    pub mode: PolicyMode,
    pub processes: Vec<String>,
}

impl Default for ProcessPolicy {
    fn default() -> Self {
        Self {
            mode: PolicyMode::Off,
            processes: Vec::new(),
        }
    }
}

impl ProcessPolicy {
    pub fn from_config(cfg: &ProcessPolicyConfig) -> Self {
        let mode = match cfg.mode.to_ascii_lowercase().as_str() {
            "allow" => PolicyMode::Allow,
            "deny" => PolicyMode::Deny,
            _ => PolicyMode::Off,
        };
        Self {
            mode,
            processes: cfg
                .processes
                .iter()
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect(),
        }
    }

    /// 进程级黑白名单校验。pid 为 0 时（部分内核回调）跳过。
    pub fn check(&self, pid: u32) -> Result<()> {
        if self.mode == PolicyMode::Off || self.processes.is_empty() || pid == 0 {
            return Ok(());
        }
        let name = process_name(pid);
        let pid_str = pid.to_string();
        let matched = self
            .processes
            .iter()
            .any(|item| item == &pid_str || name.as_deref() == Some(item.as_str()));
        match self.mode {
            PolicyMode::Allow if !matched => Err(FluxError::PermissionDenied(format!(
                "进程 {}{} 不在允许访问的白名单中",
                name.as_deref().unwrap_or("unknown"),
                pid
            ))),
            PolicyMode::Deny if matched => Err(FluxError::PermissionDenied(format!(
                "进程 {}{} 被禁止访问",
                name.as_deref().unwrap_or("unknown"),
                pid
            ))),
            _ => Ok(()),
        }
    }
}

/// 读取进程名（Linux 读 /proc；其他平台尽力而为）。
pub fn process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let trimmed = comm.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let first = cmdline.split(|b| *b == 0).next()?;
        let path = String::from_utf8_lossy(first).to_string();
        path.rsplit('/').next().map(|s| s.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .ok()?;
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if name.is_empty() {
            None
        } else {
            name.rsplit('/').next().map(|s| s.to_string())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// 标准 POSIX 权限判断（root 放行）。
pub fn check_posix(attr: &PosixAttr, uid: u32, gid: u32, mask: i32) -> bool {
    if uid == 0 {
        return true;
    }
    let mut bits = attr.mode & 0o777;
    if uid == attr.uid {
        // owner 位
    } else if gid == attr.gid {
        bits >>= 3;
    } else {
        bits >>= 6;
    }
    if mask & 4 != 0 && bits & 4 == 0 {
        return false; // read
    }
    if mask & 2 != 0 && bits & 2 == 0 {
        return false; // write
    }
    if mask & 1 != 0 && bits & 1 == 0 {
        return false; // execute
    }
    true
}

/// 权限位是否允许写入。
pub fn mode_allows_write(mode: u32) -> bool {
    mode & 0o222 != 0
}
