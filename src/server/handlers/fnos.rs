//! 飞牛 fnOS 已挂载云盘发现。
//!
//! fnOS 的“远程挂载”会把网盘/远程设备挂到一个普通目录里。FluxDrive 不需要
//! 再拿一次网盘凭证，直接把这些目录按本地目录接入即可，凭证仍由 fnOS 管理。

use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use axum::extract::State;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MountCandidate {
    pub name: String,
    pub path: String,
    pub fs_type: String,
    pub source: String,
    pub kind: String,
    pub read_only: bool,
    pub already_imported: bool,
}

/// 列出 fnOS 上可作为云盘导入的挂载目录。
pub async fn mounts(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let imported = imported_local_paths(&state);
    let (mut items, supported, message) = scan_mounts(&imported);
    items.sort_by(|a, b| a.path.cmp(&b.path));
    items.dedup_by(|a, b| a.path == b.path);
    ok(json!({
        "supported": supported,
        "message": message,
        "items": items,
        "count": items.len(),
    }))
}

fn imported_local_paths(state: &ServerState) -> HashSet<String> {
    let mut out = HashSet::new();
    for record in state.storages.list() {
        if record.provider != "local" {
            continue;
        }
        let Some(config) = state.storages.config(&record.id) else {
            continue;
        };
        for key in ["path", "root", "dir"] {
            if let Some(raw) = config.get(key).and_then(Value::as_str) {
                if let Ok(path) = std::fs::canonicalize(raw) {
                    out.insert(path.to_string_lossy().to_string());
                }
            }
        }
    }
    out
}

fn scan_mounts(imported: &HashSet<String>) -> (Vec<MountCandidate>, bool, String) {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = imported;
        (
            Vec::new(),
            false,
            "当前运行环境不是 Linux/fnOS，无法读取 /proc/self/mounts".into(),
        )
    }

    #[cfg(target_os = "linux")]
    {
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if let Ok(text) = std::fs::read_to_string("/proc/self/mounts") {
            for line in text.lines() {
                if let Some(candidate) = parse_mount_line(line) {
                    if seen.insert(candidate.path.clone()) {
                        items.push(with_imported(candidate, imported));
                    }
                }
            }
        }

        // /proc/mounts 有时只显示 bind mount；再扫一遍 fnOS 常见的“远程挂载”目录。
        for root in [
            "/vol1", "/vol2", "/vol3", "/vol4", "/mnt", "/media", "/data",
        ] {
            scan_remote_dirs(Path::new(root), 0, &mut items, &mut seen, imported);
        }

        let supported = Path::new("/proc/self/mounts").exists();
        let message = if supported {
            if items.is_empty() {
                "没有发现已挂载的云盘或远程目录".to_string()
            } else {
                format!("发现 {} 个可导入的挂载目录", items.len())
            }
        } else {
            "当前系统没有 /proc/self/mounts，无法扫描挂载".to_string()
        };
        (items, supported, message)
    }
}

#[cfg(target_os = "linux")]
fn scan_remote_dirs(
    dir: &Path,
    depth: usize,
    items: &mut Vec<MountCandidate>,
    seen: &mut HashSet<String>,
    imported: &HashSet<String>,
) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || name.starts_with('@') {
            continue;
        }
        let is_remote = name.contains("远程挂载")
            || name.contains("远程")
            || name.eq_ignore_ascii_case("remote")
            || name.eq_ignore_ascii_case("clouddrive");
        if is_remote {
            let Ok(children) = std::fs::read_dir(&path) else {
                continue;
            };
            for child in children.flatten() {
                let child_path = child.path();
                let Ok(child_meta) = child.metadata() else {
                    continue;
                };
                if !child_meta.is_dir() {
                    continue;
                }
                let child_name = child.file_name().to_string_lossy().to_string();
                if child_name.starts_with('.') {
                    continue;
                }
                let path_text = child_path.to_string_lossy().to_string();
                if !seen.insert(path_text.clone()) {
                    continue;
                }
                let kind = classify(&child_name, &path_text, "dir");
                if kind.is_empty() {
                    continue;
                }
                items.push(with_imported(
                    MountCandidate {
                        name: child_name,
                        path: path_text,
                        fs_type: "dir".into(),
                        source: path.to_string_lossy().to_string(),
                        kind,
                        read_only: false,
                        already_imported: false,
                    },
                    imported,
                ));
            }
            continue;
        }
        scan_remote_dirs(&path, depth + 1, items, seen, imported);
    }
}

#[allow(dead_code)]
fn with_imported(mut candidate: MountCandidate, imported: &HashSet<String>) -> MountCandidate {
    let canonical = std::fs::canonicalize(&candidate.path)
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| candidate.path.clone());
    candidate.already_imported = imported.contains(&canonical);
    candidate
}

#[allow(dead_code)]
fn parse_mount_line(line: &str) -> Option<MountCandidate> {
    let mut parts = line.split_whitespace();
    let source = parts.next()?.to_string();
    let target = unescape_mount_path(parts.next()?);
    let fs_type = parts.next()?.to_string();
    let options = parts.next().unwrap_or_default();
    if target == "/" || is_system_mount(&target) {
        return None;
    }
    let kind = classify(&fs_type, &target, &source);
    if kind.is_empty() {
        return None;
    }
    let name = Path::new(&target)
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| target.clone());
    Some(MountCandidate {
        name,
        path: target,
        fs_type,
        source: redact_source(&source),
        kind,
        read_only: options.split(',').any(|option| option == "ro"),
        already_imported: false,
    })
}

#[allow(dead_code)]
fn is_system_mount(path: &str) -> bool {
    [
        "/proc",
        "/sys",
        "/dev",
        "/run",
        "/boot",
        "/tmp",
        "/var/lib/docker",
        "/var/lib/containers",
        "/snap",
    ]
    .iter()
    .any(|prefix| path == *prefix || path.starts_with(&format!("{prefix}/")))
}

#[allow(dead_code)]
fn unescape_mount_path(raw: &str) -> String {
    let mut out = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let octal = &raw[i + 1..i + 4];
            if let Ok(value) = u8::from_str_radix(octal, 8) {
                out.push(value);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[allow(dead_code)]
fn classify(fs_type: &str, target: &str, source: &str) -> String {
    let lower_type = fs_type.to_ascii_lowercase();
    let lower = format!("{} {} {}", fs_type, target, source).to_ascii_lowercase();
    if lower.contains("aliyun") || lower.contains("阿里") {
        return "aliyun".into();
    }
    if lower.contains("baidu") || lower.contains("百度") {
        return "baidu".into();
    }
    if lower.contains("115") {
        return "pan115".into();
    }
    if lower.contains("quark") || lower.contains("夸克") {
        return "quark".into();
    }
    if lower.contains("clouddrive") || lower.contains("cloud_drive") {
        return "clouddrive".into();
    }
    if lower.contains("lxcfs")
        || lower.contains("gvfs")
        || lower.contains("portal")
        || lower.contains("snapfuse")
    {
        return String::new();
    }
    if lower_type.starts_with("fuse") {
        return "fuse".into();
    }
    if lower_type.contains("davfs")
        || lower_type.contains("rclone")
        || lower_type.contains("webdav")
        || lower_type.contains("cifs")
        || lower_type.contains("smb")
        || lower_type.contains("nfs")
    {
        return "network".into();
    }
    if target.contains("远程挂载") || target.contains("远程") || lower.contains("remote") {
        return "remote".into();
    }
    String::new()
}

#[allow(dead_code)]
fn redact_source(source: &str) -> String {
    // 形如 //user:password@host/share 的 CIFS 源不能把密码带到前端。
    let Some(at) = source.rfind('@') else {
        return source.to_string();
    };
    let start = if source.starts_with("//") {
        2
    } else if let Some(pos) = source.find("://") {
        pos + 3
    } else {
        return source.to_string();
    };
    if at <= start {
        return source.to_string();
    }
    let userinfo = &source[start..at];
    let Some(colon) = userinfo.find(':') else {
        return source.to_string();
    };
    let user = &userinfo[..colon];
    format!("{}{}:***@{}", &source[..start], user, &source[at + 1..])
}

/// 返回给前端的路径只允许是绝对路径，避免导入任意相对目录。
pub fn validate_import_path(raw: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() {
        return Err("挂载路径必须是绝对路径".into());
    }
    let canonical = std::fs::canonicalize(&path).map_err(|err| format!("路径不存在: {err}"))?;
    if !canonical.is_dir() {
        return Err("挂载路径不是目录".into());
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_cloud_mounts() {
        assert_eq!(classify("fuse.rclone", "/mnt/aliyun", "aliyun"), "aliyun");
        assert_eq!(classify("davfs", "/mnt/baidu", "https://dav"), "baidu");
        assert_eq!(classify("cifs", "/mnt/share", "//nas/share"), "network");
        assert_eq!(classify("ext4", "/mnt/disk", "/dev/sda1"), "");
    }

    #[test]
    fn redacts_cifs_password() {
        assert_eq!(
            redact_source("//alice:secret@nas/share"),
            "//alice:***@nas/share"
        );
        assert_eq!(redact_source("/dev/sda1"), "/dev/sda1");
        assert_eq!(redact_source("//nas/share"), "//nas/share");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parses_mount_line() {
        let line = "fuse.rclone /vol1/1000/远程挂载/阿里云盘 fuse rw,nosuid 0 0";
        let parsed = parse_mount_line(line).expect("mount");
        assert_eq!(parsed.path, "/vol1/1000/远程挂载/阿里云盘");
        assert_eq!(parsed.kind, "aliyun");
        assert!(!parsed.read_only);
    }

    #[test]
    fn unescapes_mount_path_with_chinese_and_space() {
        assert_eq!(
            unescape_mount_path("/vol1/1000/远程挂载/我的\\040网盘"),
            "/vol1/1000/远程挂载/我的 网盘"
        );
    }

    #[test]
    fn rejects_relative_import_path() {
        assert!(validate_import_path("relative/path").is_err());
    }
}
