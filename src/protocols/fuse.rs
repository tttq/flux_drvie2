//! FUSE 协议出口。
//!
//! `fuser` 仅支持 Unix；Windows 上提供同名接口并返回明确的“不支持”错误，
//! 管理后台会如实展示当前平台的 FUSE 状态。

use crate::config::MountConfig;
use crate::core::vfs::VfsCore;
use crate::utils::error::Result;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct FuseOptions {
    pub allow_other: bool,
    pub read_only: bool,
    pub default_uid: u32,
    pub default_gid: u32,
    pub attr_ttl: Duration,
    pub entry_ttl: Duration,
}

impl From<&MountConfig> for FuseOptions {
    fn from(cfg: &MountConfig) -> Self {
        Self {
            allow_other: cfg.allow_other,
            read_only: cfg.read_only,
            default_uid: cfg.default_uid,
            default_gid: cfg.default_gid,
            attr_ttl: Duration::from_secs(cfg.attr_ttl_secs.max(1)),
            entry_ttl: Duration::from_secs(cfg.entry_ttl_secs.max(1)),
        }
    }
}

pub fn supported() -> bool {
    cfg!(all(unix, feature = "fuse"))
}

pub async fn mount(vfs: VfsCore, mount_point: PathBuf, options: FuseOptions) -> Result<()> {
    #[cfg(all(unix, feature = "fuse"))]
    {
        unix::mount(vfs, mount_point, options).await
    }
    #[cfg(not(all(unix, feature = "fuse")))]
    {
        let _ = (vfs, mount_point, options);
        Err(crate::utils::error::FluxError::Unsupported(
            "当前构建未启用 FUSE 挂载（macOS 请安装 macFUSE 后自行启用 fuse 特性；Windows 请使用 WebDAV 或管理后台）".into(),
        ))
    }
}

#[cfg(all(unix, feature = "fuse"))]
mod unix {
    use super::{FuseOptions, VfsCore};
    use crate::core::permission::{check_posix, ProcessPolicy};
    use crate::core::vfs::{SetAttr, VfsNode};
    use crate::utils::error::{FluxError, Result};
    use fuser::{
        FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyCreate, ReplyData,
        ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
        TimeOrNow,
    };
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};
    use tokio::runtime::Handle;

    struct FuseFs {
        vfs: VfsCore,
        handle: Handle,
        options: FuseOptions,
        policy: ProcessPolicy,
    }

    impl FuseFs {
        fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
            self.handle.block_on(fut)
        }

        fn attr(&self, node: &VfsNode) -> FileAttr {
            let mtime = crate::utils::db::ms_to_system(node.modified_at);
            let ctime = crate::utils::db::ms_to_system(node.created_at);
            FileAttr {
                ino: node.inode as u64,
                size: node.size,
                blocks: node.size.div_ceil(512),
                atime: mtime,
                mtime,
                ctime,
                crtime: ctime,
                kind: if node.is_dir {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                },
                perm: (node.attr.mode & 0o7777) as u16,
                nlink: node.attr.nlink,
                uid: node.attr.uid,
                gid: node.attr.gid,
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }
    }

    impl Filesystem for FuseFs {
        fn lookup(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            let name = name.to_string_lossy().to_string();
            match self.block_on(self.vfs.lookup(parent as i64, &name)) {
                Ok(node) => {
                    reply.entry(&self.options.entry_ttl, &self.attr(&node), 0);
                }
                Err(err) => reply.error(err.errno()),
            }
        }

        fn getattr(&mut self, req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            match self.block_on(self.vfs.getattr(ino as i64)) {
                Ok(node) => reply.attr(&self.options.attr_ttl, &self.attr(&node)),
                Err(err) => reply.error(err.errno()),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn setattr(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            mode: Option<u32>,
            uid: Option<u32>,
            gid: Option<u32>,
            size: Option<u64>,
            _atime: Option<TimeOrNow>,
            _mtime: Option<TimeOrNow>,
            _ctime: Option<SystemTime>,
            _fh: Option<u64>,
            _crtime: Option<SystemTime>,
            _chgtime: Option<SystemTime>,
            _bkuptime: Option<SystemTime>,
            _flags: Option<u32>,
            reply: ReplyAttr,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only && (size.is_some() || mode.is_some()) {
                return reply.error(libc::EROFS);
            }
            let attrs = SetAttr {
                uid,
                gid,
                mode,
                size,
                mtime: None,
            };
            match self.block_on(self.vfs.setattr(ino as i64, attrs, "fuse")) {
                Ok(node) => reply.attr(&self.options.attr_ttl, &self.attr(&node)),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn mknod(
            &mut self,
            req: &Request<'_>,
            parent: u64,
            name: &OsStr,
            mode: u32,
            _umask: u32,
            _rdev: u32,
            reply: ReplyEntry,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            let fmt = mode & libc::S_IFMT;
            if fmt != 0 && fmt != libc::S_IFREG {
                return reply.error(libc::ENOSYS);
            }
            let name = name.to_string_lossy().to_string();
            match self.block_on(self.vfs.create(
                parent as i64,
                &name,
                mode & 0o7777,
                req.uid(),
                req.gid(),
            )) {
                Ok(node) => reply.entry(&self.options.entry_ttl, &self.attr(&node), 0),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn mkdir(
            &mut self,
            req: &Request<'_>,
            parent: u64,
            name: &OsStr,
            mode: u32,
            _umask: u32,
            reply: ReplyEntry,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            let name = name.to_string_lossy().to_string();
            match self.block_on(self.vfs.mkdir(
                parent as i64,
                &name,
                mode & 0o7777,
                req.uid(),
                req.gid(),
                "fuse",
            )) {
                Ok(node) => reply.entry(&self.options.entry_ttl, &self.attr(&node), 0),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn unlink(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            let name = name.to_string_lossy().to_string();
            match self.block_on(self.vfs.unlink(parent as i64, &name, "fuse")) {
                Ok(()) => reply.ok(),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn rmdir(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            let name = name.to_string_lossy().to_string();
            match self.block_on(self.vfs.rmdir(parent as i64, &name, "fuse")) {
                Ok(()) => reply.ok(),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn rename(
            &mut self,
            req: &Request<'_>,
            parent: u64,
            name: &OsStr,
            newparent: u64,
            newname: &OsStr,
            flags: u32,
            reply: ReplyEmpty,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            if flags != 0 {
                return reply.error(libc::ENOSYS);
            }
            let name = name.to_string_lossy().to_string();
            let newname = newname.to_string_lossy().to_string();
            match self.block_on(self.vfs.rename(
                parent as i64,
                &name,
                newparent as i64,
                &newname,
                "fuse",
            )) {
                Ok(()) => reply.ok(),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn open(&mut self, req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            let write = (flags & libc::O_ACCMODE) != libc::O_RDONLY;
            if self.options.read_only && write {
                return reply.error(libc::EROFS);
            }
            // 某些内核不会为 O_TRUNC 单独发 setattr，这里补一次截断以保证 POSIX 语义。
            if write && (flags & libc::O_TRUNC) != 0 {
                if let Err(err) = self.block_on(self.vfs.truncate(ino as i64, 0)) {
                    return reply.error(err.errno());
                }
            }
            reply.opened(0, 0);
        }

        fn read(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            _fh: u64,
            offset: i64,
            size: u32,
            _flags: i32,
            _lock_owner: Option<u64>,
            reply: ReplyData,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if offset < 0 {
                return reply.error(libc::EINVAL);
            }
            match self.block_on(self.vfs.read(ino as i64, offset as u64, size as u64)) {
                Ok(data) => reply.data(&data),
                Err(err) => reply.error(err.errno()),
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn write(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            _fh: u64,
            offset: i64,
            data: &[u8],
            _write_flags: u32,
            _flags: i32,
            _lock_owner: Option<u64>,
            reply: ReplyWrite,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            if offset < 0 {
                return reply.error(libc::EINVAL);
            }
            match self.block_on(self.vfs.write(ino as i64, offset as u64, data)) {
                Ok(written) => reply.written(written as u32),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn flush(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            _fh: u64,
            _lock_owner: u64,
            reply: ReplyEmpty,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            match self.block_on(self.vfs.flush(ino as i64, "fuse")) {
                Ok(()) => reply.ok(),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn release(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            _fh: u64,
            _flags: i32,
            _lock_owner: Option<u64>,
            _flush: bool,
            reply: ReplyEmpty,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.ok();
            }
            match self.block_on(self.vfs.flush(ino as i64, "fuse")) {
                Ok(()) => reply.ok(),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn fsync(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            _fh: u64,
            _datasync: bool,
            reply: ReplyEmpty,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            match self.block_on(self.vfs.flush(ino as i64, "fuse")) {
                Ok(()) => reply.ok(),
                Err(err) => reply.error(err.errno()),
            }
        }

        fn opendir(&mut self, req: &Request<'_>, _ino: u64, _flags: i32, reply: ReplyOpen) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            reply.opened(0, 0);
        }

        fn readdir(
            &mut self,
            req: &Request<'_>,
            ino: u64,
            _fh: u64,
            offset: i64,
            mut reply: ReplyDirectory,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            let result = self.block_on(self.vfs.readdir(ino as i64));
            let children = match result {
                Ok(children) => children,
                Err(err) => return reply.error(err.errno()),
            };
            let mut entries: Vec<(u64, FileType, String)> = Vec::with_capacity(children.len() + 2);
            entries.push((ino, FileType::Directory, ".".to_string()));
            entries.push((ino, FileType::Directory, "..".to_string()));
            for child in children {
                entries.push((
                    child.inode as u64,
                    if child.is_dir {
                        FileType::Directory
                    } else {
                        FileType::RegularFile
                    },
                    child.name,
                ));
            }
            for (idx, (ino, kind, name)) in
                entries.into_iter().enumerate().skip(offset.max(0) as usize)
            {
                if reply.add(ino, (idx + 1) as i64, kind, name) {
                    break;
                }
            }
            reply.ok();
        }

        fn access(&mut self, req: &Request<'_>, ino: u64, mask: i32, reply: ReplyEmpty) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            match self.block_on(self.vfs.getattr(ino as i64)) {
                Ok(node) => {
                    if check_posix(&node.attr, req.uid(), req.gid(), mask) {
                        reply.ok();
                    } else {
                        reply.error(libc::EACCES);
                    }
                }
                Err(err) => reply.error(err.errno()),
            }
        }

        fn create(
            &mut self,
            req: &Request<'_>,
            parent: u64,
            name: &OsStr,
            mode: u32,
            _umask: u32,
            _flags: i32,
            reply: ReplyCreate,
        ) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            if self.options.read_only {
                return reply.error(libc::EROFS);
            }
            let name = name.to_string_lossy().to_string();
            match self.block_on(self.vfs.create(
                parent as i64,
                &name,
                mode & 0o7777,
                req.uid(),
                req.gid(),
            )) {
                Ok(node) => {
                    reply.created(&self.options.entry_ttl, &self.attr(&node), 0, 0, 0);
                }
                Err(err) => reply.error(err.errno()),
            }
        }

        fn statfs(&mut self, req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
            if let Err(err) = self.policy.check(req.pid()) {
                return reply.error(err.errno());
            }
            let stat = self.block_on(self.vfs.disk_stat());
            let files = self.block_on(self.vfs.count_nodes()).max(0) as u64;
            reply.statfs(
                stat.total / 4096,
                stat.free / 4096,
                stat.free / 4096,
                files,
                0,
                4096,
                255,
                4096,
            );
        }
    }

    pub async fn mount(vfs: VfsCore, mount_point: PathBuf, options: FuseOptions) -> Result<()> {
        if !mount_point.exists() {
            std::fs::create_dir_all(&mount_point).map_err(|err| {
                FluxError::Config(format!("无法创建挂载点 {}: {err}", mount_point.display()))
            })?;
        }
        let handle = Handle::current();
        let policy = ProcessPolicy::from_config(&vfs.config().security.process_policy);
        let fs = FuseFs {
            vfs,
            handle,
            options: options.clone(),
            policy,
        };
        let mut mounts = vec![
            MountOption::FSName("flux_drive2".to_string()),
            MountOption::DefaultPermissions,
        ];
        if options.allow_other {
            // fuser 的 AutoUnmount 依赖 allow_other/allow_root，单独启用会挂载失败。
            mounts.push(MountOption::AutoUnmount);
            mounts.push(MountOption::AllowOther);
        }
        if options.read_only {
            mounts.push(MountOption::RO);
        }
        tokio::task::spawn_blocking(move || {
            fuser::mount2(fs, &mount_point, &mounts)
                .map_err(|err| FluxError::Io(std::io::Error::other(err.to_string())))
        })
        .await
        .map_err(|err| FluxError::Internal(format!("FUSE 挂载线程异常: {err}")))?
    }

    #[allow(dead_code)]
    fn _duration_seconds(value: Duration) -> u64 {
        value.as_secs()
    }
}
