//! 把命名层挂载成 FUSE 文件系统。
//!
//! 内核通过 inode 编号访问：根目录编号 1，与命名层一致。目录读取在打开时取一份快照，
//! 偏移就是快照里的序号。每次 `flush`（对应应用的 close）和 `fsync` 都把数据刷出。

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use filestore_core::clock::Timestamp;
use filestore_core::naming::{
    Attr, Ctx, DirEntry, Fs, FsError, Kind, RenameFlags as NameRenameFlags, SetAttr, XattrFlag,
};
use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, FopenFlags, Generation, INodeNo,
    LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, SessionACL,
    TimeOrNow, WriteFlags,
};

/// 内核缓存属性和目录项的时间。命名层是唯一的写者，但网络之外的修改（命令行直接改库）
/// 要等这么久才会被挂载点看到。
const TTL: Duration = Duration::from_secs(1);
const BLOCK: u32 = 4096;

struct DirHandle {
    entries: Vec<(u64, FileType, String)>,
}

struct FileHandleState {
    written: bool,
}

pub struct FuseFs {
    fs: Arc<Fs>,
    next_fh: AtomicU64,
    files: Mutex<HashMap<u64, FileHandleState>>,
    dirs: Mutex<HashMap<u64, DirHandle>>,
}

impl FuseFs {
    pub fn new(fs: Arc<Fs>) -> Self {
        FuseFs {
            fs,
            next_fh: AtomicU64::new(1),
            files: Mutex::default(),
            dirs: Mutex::default(),
        }
    }

    fn fh(&self) -> u64 {
        self.next_fh.fetch_add(1, Ordering::Relaxed)
    }
}

fn ctx(req: &Request) -> Ctx {
    Ctx {
        uid: req.uid().unwrap_or(0),
        gid: req.gid().unwrap_or(0),
        groups: vec![],
    }
}

/// 带附加组的调用者身份：请求里只有 uid 和 gid，附加组要从进程信息里读。
/// 只在需要按组判断的操作（改属主属组）里用。读不到时退回没有附加组。
fn ctx_with_groups(req: &Request) -> Ctx {
    let mut c = ctx(req);
    c.groups = supplementary_groups(req.pid());
    c
}

/// Linux 从 `/proc` 读。其他系统没有这个办法，退回没有附加组：
/// 非属主的用户按附加组改组归属会被拒绝，其余不受影响。
#[cfg(target_os = "linux")]
fn supplementary_groups(pid: u32) -> Vec<u32> {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
        return vec![];
    };
    status
        .lines()
        .find(|l| l.starts_with("Groups:"))
        .map(|line| {
            line.trim_start_matches("Groups:")
                .split_whitespace()
                .filter_map(|g| g.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn supplementary_groups(_pid: u32) -> Vec<u32> {
    vec![]
}

// macOS 上同样的两个意思叫 RENAME_EXCL 和 RENAME_SWAP。
#[cfg(target_os = "macos")]
const NO_REPLACE: fuser::RenameFlags = fuser::RenameFlags::RENAME_EXCL;
#[cfg(target_os = "macos")]
const EXCHANGE: fuser::RenameFlags = fuser::RenameFlags::RENAME_SWAP;
#[cfg(not(target_os = "macos"))]
const NO_REPLACE: fuser::RenameFlags = fuser::RenameFlags::RENAME_NOREPLACE;
#[cfg(not(target_os = "macos"))]
const EXCHANGE: fuser::RenameFlags = fuser::RenameFlags::RENAME_EXCHANGE;

fn err(e: &FsError) -> Errno {
    Errno::from_i32(e.errno())
}

fn time(t: Timestamp) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(t.0)
}

fn file_type(k: Kind) -> FileType {
    match k {
        Kind::File => FileType::RegularFile,
        Kind::Dir => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
        Kind::Fifo => FileType::NamedPipe,
        Kind::Socket => FileType::Socket,
        Kind::CharDev => FileType::CharDevice,
        Kind::BlockDev => FileType::BlockDevice,
    }
}

fn attr(a: &Attr) -> FileAttr {
    FileAttr {
        ino: INodeNo(a.ino),
        size: a.length,
        blocks: a.length.div_ceil(512),
        atime: time(a.atime),
        mtime: time(a.mtime),
        ctime: time(a.ctime),
        crtime: time(a.ctime),
        kind: file_type(a.kind),
        perm: a.mode & 0o7777,
        nlink: a.nlink,
        uid: a.uid,
        gid: a.gid,
        rdev: a.rdev,
        blksize: BLOCK,
        flags: 0,
    }
}

fn name(s: &OsStr) -> Result<&str, Errno> {
    s.to_str().ok_or(Errno::EINVAL)
}

fn timestamp(t: TimeOrNow, now: Timestamp) -> Timestamp {
    match t {
        TimeOrNow::Now => now,
        TimeOrNow::SpecificTime(s) => Timestamp(
            s.duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        ),
    }
}

impl fuser::Filesystem for FuseFs {
    fn lookup(&self, req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEntry) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.lookup(&ctx(req), parent.0, n) {
            Ok(a) => reply.entry(&TTL, &attr(&a), Generation(0)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.fs.getattr(ino.0) {
            Ok(a) => reply.attr(&TTL, &attr(&a)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let now = Timestamp(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
        );
        let set = SetAttr {
            // 通过文件句柄截断（ftruncate）：内核已经按打开时的模式放行。
            opened_for_write: fh.is_some() && size.is_some(),
            times_now: (atime.is_some() || mtime.is_some())
                && !matches!(atime, Some(TimeOrNow::SpecificTime(_)))
                && !matches!(mtime, Some(TimeOrNow::SpecificTime(_))),
            mode: mode.map(|m| (m & 0o7777) as u16),
            uid,
            gid,
            size,
            atime: atime.map(|t| timestamp(t, now)),
            mtime: mtime.map(|t| timestamp(t, now)),
        };
        // 内核为了清掉 setuid/setgid 位发来的只带模式的请求，不是用户的 chmod，不查所有者。
        let only_mode = set.mode.is_some()
            && set.uid.is_none()
            && set.gid.is_none()
            && set.size.is_none()
            && set.atime.is_none()
            && set.mtime.is_none();
        // 只是在清掉 setuid/setgid 位（内核写文件时发来的）：新模式等于现模式去掉这两位。
        let only_clears_priv_bits = only_mode
            && self.fs.getattr(ino.0).is_ok_and(|cur| {
                let new = set.mode.unwrap_or(0);
                new != cur.mode && new == cur.mode & !0o6000
            });
        let c = if only_mode && (kill_suid_gid || only_clears_priv_bits) {
            Ctx::root()
        } else if set.uid.is_some() || set.gid.is_some() {
            ctx_with_groups(req)
        } else {
            ctx(req)
        };
        match self.fs.setattr(&c, ino.0, &set) {
            Ok(a) => reply.attr(&TTL, &attr(&a)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.fs.readlink(ino.0) {
            Ok(t) => reply.data(t.as_bytes()),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        // S_IF* 在 macOS 上是 u16，Linux 上是 u32，所以这里的转换在 Linux 上是多余的。
        #[allow(clippy::unnecessary_cast)]
        let kind = match mode & libc::S_IFMT as u32 {
            m if m == libc::S_IFREG as u32 => Kind::File,
            m if m == libc::S_IFIFO as u32 => Kind::Fifo,
            m if m == libc::S_IFSOCK as u32 => Kind::Socket,
            m if m == libc::S_IFCHR as u32 => Kind::CharDev,
            m if m == libc::S_IFBLK as u32 => Kind::BlockDev,
            _ => return reply.error(Errno::EINVAL),
        };
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let (m, u) = ((mode & 0o7777) as u16, umask as u16);
        let r = if kind == Kind::File {
            self.fs.create(&ctx(req), parent.0, n, m, u)
        } else {
            self.fs.mknod(&ctx(req), parent.0, n, kind, m, u, rdev)
        };
        match r {
            Ok(a) => reply.entry(&TTL, &attr(&a), Generation(0)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self
            .fs
            .mkdir(&ctx(req), parent.0, n, (mode & 0o7777) as u16, umask as u16)
        {
            Ok(a) => reply.entry(&TTL, &attr(&a), Generation(0)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn unlink(&self, req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.unlink(&ctx(req), parent.0, n) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.rmdir(&ctx(req), parent.0, n) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let (n, t) = match (name(link_name), target.to_str()) {
            (Ok(n), Some(t)) => (n, t),
            _ => return reply.error(Errno::EINVAL),
        };
        match self.fs.symlink(&ctx(req), parent.0, n, t) {
            Ok(a) => reply.entry(&TTL, &attr(&a), Generation(0)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: fuser::RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let (n, nn) = match (name(n), name(newname)) {
            (Ok(a), Ok(b)) => (a, b),
            _ => return reply.error(Errno::EINVAL),
        };
        let f = NameRenameFlags {
            no_replace: flags.contains(NO_REPLACE),
            exchange: flags.contains(EXCHANGE),
        };
        match self.fs.rename(&ctx(req), parent.0, n, newparent.0, nn, f) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn link(
        &self,
        req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let n = match name(newname) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.link(&ctx(req), ino.0, newparent.0, n) {
            Ok(a) => reply.entry(&TTL, &attr(&a), Generation(0)),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let acc = flags.0 & libc::O_ACCMODE;
        let (read, write) = (
            acc == libc::O_RDONLY || acc == libc::O_RDWR,
            acc != libc::O_RDONLY,
        );
        match self.fs.open(&ctx(req), ino.0, read, write) {
            Ok(()) => {
                let fh = self.fh();
                self.files
                    .lock()
                    .unwrap()
                    .insert(fh, FileHandleState { written: false });
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let c = ctx(req);
        let a = match self
            .fs
            .create(&c, parent.0, n, (mode & 0o7777) as u16, umask as u16)
        {
            Ok(a) => a,
            Err(e) => return reply.error(err(&e)),
        };
        // 刚创建的文件，权限位可能不允许创建者按请求的方式打开（例如只读权限的新文件）：
        // 按 POSIX，create 的打开不受新文件权限位限制，所以以超级用户身份登记打开。
        match self.fs.open(&Ctx::root(), a.ino, true, true) {
            Ok(()) => {
                let fh = self.fh();
                self.files
                    .lock()
                    .unwrap()
                    .insert(fh, FileHandleState { written: false });
                reply.created(
                    &TTL,
                    &attr(&a),
                    Generation(0),
                    FileHandle(fh),
                    FopenFlags::empty(),
                );
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.fs.read(ino.0, offset, size as u64) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _wf: WriteFlags,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.fs.write(&ctx(req), ino.0, offset, data) {
            Ok(()) => {
                if let Some(h) = self.files.lock().unwrap().get_mut(&fh.0) {
                    h.written = true;
                }
                reply.written(data.len() as u32);
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        let written = self
            .files
            .lock()
            .unwrap()
            .get(&fh.0)
            .is_some_and(|h| h.written);
        if !written {
            return reply.ok();
        }
        match self.fs.flush(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.fs.flush(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.files.lock().unwrap().remove(&fh.0);
        match self.fs.close(ino.0) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn opendir(&self, req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let c = ctx(req);
        let result = (|| -> Result<Vec<(u64, FileType, String)>, FsError> {
            // 打开目录只需要读权限；用 lookup 取 . 和 .. 会要求执行权限，所以直接取上一级。
            let up = self.fs.parent_of_dir(ino.0)?;
            let mut v = vec![
                (ino.0, FileType::Directory, ".".to_string()),
                (up, FileType::Directory, "..".to_string()),
            ];
            let mut after: Option<String> = None;
            loop {
                let page: Vec<DirEntry> = self.fs.readdir(&c, ino.0, after.as_deref(), 1000)?;
                let Some(last) = page.last() else { break };
                after = Some(last.name.clone());
                v.extend(page.into_iter().map(|e| (e.ino, file_type(e.kind), e.name)));
            }
            Ok(v)
        })();
        match result {
            Ok(entries) => {
                let fh = self.fh();
                self.dirs.lock().unwrap().insert(fh, DirHandle { entries });
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let dirs = self.dirs.lock().unwrap();
        let Some(d) = dirs.get(&fh.0) else {
            return reply.error(Errno::EBADF);
        };
        for (i, (ino, kind, n)) in d.entries.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*ino), i as u64 + 1, *kind, n) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.dirs.lock().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match self.fs.statfs() {
            Ok((total, free, inodes)) => {
                let b = BLOCK as u64;
                reply.statfs(
                    total / b,
                    free / b,
                    free / b,
                    inodes + (free / b),
                    free / b,
                    BLOCK,
                    255,
                    BLOCK,
                );
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn access(&self, _req: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        // 权限由内核按 default_permissions 检查；这里只确认 inode 存在。
        match self.fs.getattr(ino.0) {
            Ok(_) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn setxattr(
        &self,
        req: &Request,
        ino: INodeNo,
        n: &OsStr,
        value: &[u8],
        flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        let flag = if flags & libc::XATTR_CREATE != 0 {
            XattrFlag::Create
        } else if flags & libc::XATTR_REPLACE != 0 {
            XattrFlag::Replace
        } else {
            XattrFlag::Any
        };
        match self.fs.set_xattr(&ctx(req), ino.0, n, value, flag) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn getxattr(&self, req: &Request, ino: INodeNo, n: &OsStr, size: u32, reply: ReplyXattr) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.get_xattr(&ctx(req), ino.0, n) {
            Ok(v) if size == 0 => reply.size(v.len() as u32),
            Ok(v) if v.len() <= size as usize => reply.data(&v),
            Ok(_) => reply.error(Errno::ERANGE),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        match self.fs.list_xattr(ino.0) {
            Ok(names) => {
                let mut buf = Vec::new();
                for n in names {
                    buf.extend_from_slice(n.as_bytes());
                    buf.push(0);
                }
                if size == 0 {
                    reply.size(buf.len() as u32);
                } else if buf.len() <= size as usize {
                    reply.data(&buf);
                } else {
                    reply.error(Errno::ERANGE);
                }
            }
            Err(e) => reply.error(err(&e)),
        }
    }

    fn removexattr(&self, req: &Request, ino: INodeNo, n: &OsStr, reply: ReplyEmpty) {
        let n = match name(n) {
            Ok(n) => n,
            Err(e) => return reply.error(e),
        };
        match self.fs.remove_xattr(&ctx(req), ino.0, n) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(err(&e)),
        }
    }

    fn fallocate(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _offset: u64,
        _length: u64,
        _mode: i32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn destroy(&mut self) {
        // 卸载时把还没刷出的数据写出去。
        self.fs.flush_all();
    }
}

/// 挂载并阻塞，直到被卸载（例如 `fusermount3 -u`）。`allow_other` 让其他用户也能访问
/// （需要 /etc/fuse.conf 里启用 user_allow_other，除非以超级用户运行）。
pub fn mount(fs: Arc<Fs>, mountpoint: &Path, allow_other: bool) -> std::io::Result<()> {
    let mut cfg = Config::default();
    cfg.mount_options = vec![
        MountOption::FSName("filestore".into()),
        MountOption::Subtype("filestore".into()),
        MountOption::DefaultPermissions,
    ];
    if allow_other {
        cfg.acl = SessionACL::All;
    }
    cfg.n_threads = Some(4);
    fuser::mount(FuseFs::new(fs.clone()), mountpoint, &cfg)?;
    fs.flush_all();
    Ok(())
}
