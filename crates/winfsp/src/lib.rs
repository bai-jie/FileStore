//! Windows 挂载：用 WinFsp 把文件系统挂成一个盘符或一个目录。
//!
//! 运行需要装好 WinFsp。Windows 没有 uid/gid 和权限位，访问控制由一份固定的、允许所有人
//! 完全访问的安全描述符代替；真正的文件属主和权限位不显示，也不能修改。
//! 名字区分大小写（和文件系统一致），Windows 自带程序对此基本没有问题。
#![cfg(windows)]

use std::sync::Arc;

use filestore_core::clock::Timestamp;
use filestore_core::naming::{Attr, Ctx, Fs, FsError, Ino, Kind, ROOT, RenameFlags, SetAttr};
use winfsp_wrs::{
    CleanupFlags, CreateFileInfo, CreateOptions, DirInfo, FileAccessRights, FileAttributes,
    FileInfo, FileSystem, FileSystemInterface, NTSTATUS, PSecurityDescriptor, Params,
    SecurityDescriptor, U16CStr, U16CString, U16String, VolumeInfo, VolumeParams, WriteMode,
};

pub use winfsp_wrs::init;

const fn nt(code: u32) -> NTSTATUS {
    code as i32
}
const STATUS_INVALID_PARAMETER: NTSTATUS = nt(0xC000_000D);
const STATUS_END_OF_FILE: NTSTATUS = nt(0xC000_0011);
const STATUS_ACCESS_DENIED: NTSTATUS = nt(0xC000_0022);
const STATUS_MEDIA_WRITE_PROTECTED: NTSTATUS = nt(0xC000_00A2);
const STATUS_OBJECT_NAME_INVALID: NTSTATUS = nt(0xC000_0033);
const STATUS_OBJECT_NAME_NOT_FOUND: NTSTATUS = nt(0xC000_0034);
const STATUS_OBJECT_NAME_COLLISION: NTSTATUS = nt(0xC000_0035);
const STATUS_OBJECT_PATH_NOT_FOUND: NTSTATUS = nt(0xC000_003A);
const STATUS_FILE_IS_A_DIRECTORY: NTSTATUS = nt(0xC000_00BA);
const STATUS_UNEXPECTED_IO_ERROR: NTSTATUS = nt(0xC000_00E9);
const STATUS_NOT_A_DIRECTORY: NTSTATUS = nt(0xC000_0103);
const STATUS_DIRECTORY_NOT_EMPTY: NTSTATUS = nt(0xC000_0101);

fn status(e: FsError) -> NTSTATUS {
    match e {
        FsError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        FsError::Exists => STATUS_OBJECT_NAME_COLLISION,
        FsError::NotDir => STATUS_NOT_A_DIRECTORY,
        FsError::IsDir => STATUS_FILE_IS_A_DIRECTORY,
        FsError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        FsError::Access | FsError::Perm => STATUS_ACCESS_DENIED,
        FsError::Invalid => STATUS_INVALID_PARAMETER,
        FsError::NameTooLong => STATUS_OBJECT_NAME_INVALID,
        _ => STATUS_UNEXPECTED_IO_ERROR,
    }
}

/// 1601-01-01 到 1970-01-01 之间的 100 纳秒数。
const EPOCH_DIFF: u64 = 116_444_736_000_000_000;

fn filetime(t: Timestamp) -> u64 {
    t.0 * 10_000 + EPOCH_DIFF
}

/// 0 表示“不改”。
fn from_filetime(ft: u64) -> Option<Timestamp> {
    (ft > EPOCH_DIFF && ft != u64::MAX).then(|| Timestamp((ft - EPOCH_DIFF) / 10_000))
}

const ALLOCATION_UNIT: u64 = 4096;

fn info(a: &Attr) -> FileInfo {
    let mut i = FileInfo::default();
    let (attrs, len) = match a.kind {
        Kind::Dir => (FileAttributes::DIRECTORY, 0),
        _ => (FileAttributes::NORMAL, a.length),
    };
    i.set_file_attributes(attrs)
        .set_file_size(len)
        .set_allocation_size(len.div_ceil(ALLOCATION_UNIT) * ALLOCATION_UNIT)
        .set_creation_time(filetime(a.ctime))
        .set_last_access_time(filetime(a.atime))
        .set_last_write_time(filetime(a.mtime))
        .set_change_time(filetime(a.ctime))
        .set_index_number(a.ino)
        .set_hard_links(a.nlink);
    i
}

/// 一个打开的句柄。
pub struct Handle {
    ino: Ino,
    dir: bool,
}

pub struct Adapter {
    fs: Arc<Fs>,
    /// 这个挂载的根对应文件系统里的哪个目录。
    root: Ino,
    /// 只读挂载：所有会改动内容的操作都拒绝。
    read_only: bool,
    ctx: Ctx,
    sd: SecurityDescriptor,
}

impl Adapter {
    fn new(fs: Arc<Fs>, root: Ino, read_only: bool) -> Result<Self, String> {
        // 所有者和组是管理员，系统、管理员和所有人都完全访问。
        let sddl = U16CString::from_str("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)")
            .map_err(|e| e.to_string())?;
        Ok(Self {
            fs,
            root,
            read_only,
            ctx: Ctx::root(),
            sd: SecurityDescriptor::from_wstr(&sddl)?,
        })
    }

    fn writable(&self) -> Result<(), NTSTATUS> {
        if self.read_only {
            Err(STATUS_MEDIA_WRITE_PROTECTED)
        } else {
            Ok(())
        }
    }

    fn parts(name: &U16CStr) -> Result<Vec<String>, NTSTATUS> {
        let s = name.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?;
        Ok(s.split('\\')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// 沿路径走到最后一级的上一级；中间缺了或不是目录是“路径不存在”。
    fn walk_dirs(&self, dirs: &[String]) -> Result<Attr, NTSTATUS> {
        let mut cur = self.fs.getattr(self.root).map_err(status)?;
        for p in dirs {
            cur = match self.fs.lookup(&self.ctx, cur.ino, p) {
                Ok(a) if a.kind == Kind::Dir => a,
                Ok(_) | Err(FsError::NotFound) | Err(FsError::NotDir) => {
                    return Err(STATUS_OBJECT_PATH_NOT_FOUND);
                }
                Err(e) => return Err(status(e)),
            };
        }
        Ok(cur)
    }

    fn resolve(&self, name: &U16CStr) -> Result<Attr, NTSTATUS> {
        let parts = Self::parts(name)?;
        let Some((leaf, dirs)) = parts.split_last() else {
            return self.fs.getattr(self.root).map_err(status);
        };
        let parent = self.walk_dirs(dirs)?;
        self.fs.lookup(&self.ctx, parent.ino, leaf).map_err(status)
    }

    /// 上一级目录和最后一级的名字。
    fn resolve_parent(&self, name: &U16CStr) -> Result<(Attr, String), NTSTATUS> {
        let parts = Self::parts(name)?;
        let Some((leaf, dirs)) = parts.split_last() else {
            return Err(STATUS_ACCESS_DENIED);
        };
        Ok((self.walk_dirs(dirs)?, leaf.clone()))
    }

    fn handle(&self, a: &Attr) -> Result<Arc<Handle>, NTSTATUS> {
        let dir = a.kind == Kind::Dir;
        if !dir {
            self.fs.open(&self.ctx, a.ino, true, true).map_err(status)?;
        }
        Ok(Arc::new(Handle { ino: a.ino, dir }))
    }

    fn attr(&self, h: &Handle) -> Result<Attr, NTSTATUS> {
        self.fs.getattr(h.ino).map_err(status)
    }

    fn truncate(&self, h: &Handle, size: u64) -> Result<(), NTSTATUS> {
        let set = SetAttr {
            opened_for_write: true,
            size: Some(size),
            ..SetAttr::default()
        };
        self.fs.setattr(&self.ctx, h.ino, &set).map_err(status)?;
        Ok(())
    }
}

impl FileSystemInterface for Adapter {
    type FileContext = Arc<Handle>;

    const GET_VOLUME_INFO_DEFINED: bool = true;
    const GET_SECURITY_BY_NAME_DEFINED: bool = true;
    const CREATE_DEFINED: bool = true;
    const OPEN_DEFINED: bool = true;
    const OVERWRITE_DEFINED: bool = true;
    const CLEANUP_DEFINED: bool = true;
    const CLOSE_DEFINED: bool = true;
    const READ_DEFINED: bool = true;
    const WRITE_DEFINED: bool = true;
    const FLUSH_DEFINED: bool = true;
    const GET_FILE_INFO_DEFINED: bool = true;
    const SET_BASIC_INFO_DEFINED: bool = true;
    const SET_FILE_SIZE_DEFINED: bool = true;
    const CAN_DELETE_DEFINED: bool = true;
    const RENAME_DEFINED: bool = true;
    const GET_SECURITY_DEFINED: bool = true;
    const SET_SECURITY_DEFINED: bool = true;
    const READ_DIRECTORY_DEFINED: bool = true;

    fn get_volume_info(&self) -> Result<VolumeInfo, NTSTATUS> {
        let (total, free, _) = self.fs.statfs().map_err(status)?;
        VolumeInfo::new(total, free, &U16String::from_str("FileStore"))
            .map_err(|_| STATUS_INVALID_PARAMETER)
    }

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _find_reparse_point: impl Fn() -> Option<FileAttributes>,
    ) -> Result<(FileAttributes, PSecurityDescriptor, bool), NTSTATUS> {
        let a = self.resolve(file_name)?;
        let attrs = if a.kind == Kind::Dir {
            FileAttributes::DIRECTORY
        } else {
            FileAttributes::NORMAL
        };
        Ok((attrs, self.sd.as_ptr(), false))
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_file_info: CreateFileInfo,
        _security_descriptor: SecurityDescriptor,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        self.writable()?;
        let (parent, leaf) = self.resolve_parent(file_name)?;
        let a = if create_file_info
            .create_options
            .is(CreateOptions::FILE_DIRECTORY_FILE)
        {
            self.fs.mkdir(&self.ctx, parent.ino, &leaf, 0o755, 0)
        } else {
            self.fs.create(&self.ctx, parent.ino, &leaf, 0o644, 0)
        }
        .map_err(status)?;
        Ok((self.handle(&a)?, info(&a)))
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: CreateOptions,
        _granted_access: FileAccessRights,
    ) -> Result<(Self::FileContext, FileInfo), NTSTATUS> {
        let a = self.resolve(file_name)?;
        let is_dir = a.kind == Kind::Dir;
        if create_options.is(CreateOptions::FILE_DIRECTORY_FILE) && !is_dir {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        if create_options.is(CreateOptions::FILE_NON_DIRECTORY_FILE) && is_dir {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        Ok((self.handle(&a)?, info(&a)))
    }

    fn overwrite(
        &self,
        file_context: Self::FileContext,
        _file_attributes: FileAttributes,
        _replace_file_attributes: bool,
        _allocation_size: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        self.writable()?;
        self.truncate(&file_context, 0)?;
        Ok(info(&self.attr(&file_context)?))
    }

    fn cleanup(
        &self,
        file_context: Self::FileContext,
        file_name: Option<&U16CStr>,
        flags: CleanupFlags,
    ) {
        if !file_context.dir {
            let _ = self.fs.flush(file_context.ino);
        }
        if flags.is(CleanupFlags::DELETE)
            && let Some(name) = file_name
            && let Ok((parent, leaf)) = self.resolve_parent(name)
        {
            let _ = if file_context.dir {
                self.fs.rmdir(&self.ctx, parent.ino, &leaf)
            } else {
                self.fs.unlink(&self.ctx, parent.ino, &leaf)
            };
        }
    }

    fn close(&self, file_context: Self::FileContext) {
        if !file_context.dir {
            let _ = self.fs.close(file_context.ino);
        }
    }

    fn read(
        &self,
        file_context: Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> Result<usize, NTSTATUS> {
        let a = self.attr(&file_context)?;
        if a.kind == Kind::Dir {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        if offset >= a.length {
            return Err(STATUS_END_OF_FILE);
        }
        let n = (buffer.len() as u64).min(a.length - offset);
        let data = self.fs.read(file_context.ino, offset, n).map_err(status)?;
        buffer[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }

    fn write(
        &self,
        file_context: Self::FileContext,
        buffer: &[u8],
        mode: WriteMode,
    ) -> Result<(usize, FileInfo), NTSTATUS> {
        self.writable()?;
        let a = self.attr(&file_context)?;
        let (offset, data) = match mode {
            WriteMode::Normal { offset } => (offset, buffer),
            WriteMode::WriteToEOF => (a.length, buffer),
            // 不扩大文件：超出末尾的部分丢掉。
            WriteMode::ConstrainedIO { offset } => {
                if offset >= a.length {
                    return Ok((0, info(&a)));
                }
                let n = (buffer.len() as u64).min(a.length - offset) as usize;
                (offset, &buffer[..n])
            }
        };
        self.fs
            .write(&self.ctx, file_context.ino, offset, data)
            .map_err(status)?;
        Ok((data.len(), info(&self.attr(&file_context)?)))
    }

    fn flush(&self, file_context: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        if !file_context.dir {
            self.fs.flush(file_context.ino).map_err(status)?;
        }
        Ok(info(&self.attr(&file_context)?))
    }

    fn get_file_info(&self, file_context: Self::FileContext) -> Result<FileInfo, NTSTATUS> {
        Ok(info(&self.attr(&file_context)?))
    }

    fn set_basic_info(
        &self,
        file_context: Self::FileContext,
        _file_attributes: FileAttributes,
        _creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        _change_time: u64,
    ) -> Result<FileInfo, NTSTATUS> {
        let set = SetAttr {
            atime: from_filetime(last_access_time),
            mtime: from_filetime(last_write_time),
            ..SetAttr::default()
        };
        if set.atime.is_some() || set.mtime.is_some() {
            self.writable()?;
            self.fs
                .setattr(&self.ctx, file_context.ino, &set)
                .map_err(status)?;
        }
        Ok(info(&self.attr(&file_context)?))
    }

    fn set_file_size(
        &self,
        file_context: Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
    ) -> Result<FileInfo, NTSTATUS> {
        self.writable()?;
        let a = self.attr(&file_context)?;
        // 预分配大小没有意义；但分配大小比文件小意味着截断。
        if !set_allocation_size || new_size < a.length {
            self.truncate(&file_context, new_size)?;
        }
        Ok(info(&self.attr(&file_context)?))
    }

    fn can_delete(
        &self,
        file_context: Self::FileContext,
        _file_name: &U16CStr,
    ) -> Result<(), NTSTATUS> {
        self.writable()?;
        if file_context.dir
            && !self
                .fs
                .readdir(&self.ctx, file_context.ino, None, 1)
                .map_err(status)?
                .is_empty()
        {
            return Err(STATUS_DIRECTORY_NOT_EMPTY);
        }
        Ok(())
    }

    fn rename(
        &self,
        _file_context: Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<(), NTSTATUS> {
        self.writable()?;
        let (sp, sn) = self.resolve_parent(file_name)?;
        let (dp, dn) = self.resolve_parent(new_file_name)?;
        let flags = RenameFlags {
            no_replace: !replace_if_exists,
            exchange: false,
        };
        self.fs
            .rename(&self.ctx, sp.ino, &sn, dp.ino, &dn, flags)
            .map_err(status)
    }

    fn get_security(
        &self,
        _file_context: Self::FileContext,
    ) -> Result<PSecurityDescriptor, NTSTATUS> {
        Ok(self.sd.as_ptr())
    }

    fn set_security(
        &self,
        _file_context: Self::FileContext,
        _security_information: u32,
        _modification_descriptor: PSecurityDescriptor,
    ) -> Result<(), NTSTATUS> {
        // 没有地方保存，忽略。
        Ok(())
    }

    fn read_directory(
        &self,
        file_context: Self::FileContext,
        marker: Option<&U16CStr>,
        mut add_dir_info: impl FnMut(DirInfo) -> bool,
    ) -> Result<(), NTSTATUS> {
        let dir = self.attr(&file_context)?;
        let marker = match marker {
            Some(m) => Some(m.to_string().map_err(|_| STATUS_OBJECT_NAME_INVALID)?),
            None => None,
        };
        let mut after: Option<String> = None;
        let is_root = file_context.ino == self.root;
        // 非根目录先给出 "." 和 ".."。
        let mut next_dot = if is_root { 2 } else { 0 };
        match marker.as_deref() {
            None => {}
            Some(".") => next_dot = next_dot.max(1),
            Some("..") => next_dot = 2,
            Some(m) => {
                next_dot = 2;
                after = Some(m.to_string());
            }
        }
        while next_dot < 2 {
            let name = if next_dot == 0 { "." } else { ".." };
            let target = if next_dot == 0 || is_root {
                dir.clone()
            } else {
                let p = self.fs.parent_of_dir(file_context.ino).map_err(status)?;
                self.fs.getattr(p).map_err(status)?
            };
            if !add_dir_info(DirInfo::from_str(info(&target), name)) {
                return Ok(());
            }
            next_dot += 1;
        }
        loop {
            let page = self
                .fs
                .readdir(&self.ctx, file_context.ino, after.as_deref(), 256)
                .map_err(status)?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = Some(last.name.clone());
            for e in &page {
                // 目录项名字最长 255 个 UTF-16 单元。
                if e.name.encode_utf16().count() > 255 {
                    continue;
                }
                let Ok(a) = self.fs.getattr(e.ino) else {
                    continue;
                };
                if !add_dir_info(DirInfo::from_str(info(&a), &e.name)) {
                    return Ok(());
                }
            }
        }
    }
}

/// 一个正在运行的挂载。
pub struct Mounted(FileSystem);

impl Mounted {
    pub fn stop(self) {
        self.0.stop();
    }
}

/// 挂载选项。
#[derive(Clone, Default)]
pub struct MountOptions {
    /// 挂载文件系统里的哪个目录（inode 号）；0 表示整个文件系统。
    pub root: Ino,
    pub read_only: bool,
}

/// 把文件系统挂到 `mountpoint`（盘符如 `Z:` 或一个目录）；`None` 用最后一个可用的盘符。
/// 先要调用一次 [`init`]，没装 WinFsp 时它会报错。同一个进程里可以挂多个。
pub fn mount(
    fs: Arc<Fs>,
    mountpoint: Option<&str>,
    opts: &MountOptions,
) -> Result<Mounted, String> {
    let mut vp = VolumeParams::default();
    vp.set_sector_size(4096)
        .set_sectors_per_allocation_unit(1)
        .set_max_component_length(255)
        .set_file_info_timeout(1000)
        .set_case_sensitive_search(true)
        .set_case_preserved_names(true)
        .set_unicode_on_disk(true)
        .set_persistent_acls(true)
        .set_post_cleanup_when_modified_only(true)
        .set_read_only_volume(opts.read_only)
        .set_volume_serial_number(0x4653_0001);
    let name = U16CString::from_str("FileStore").map_err(|e| e.to_string())?;
    let _ = vp.set_file_system_name(&name);
    let mp = mountpoint
        .map(U16CString::from_str)
        .transpose()
        .map_err(|e| e.to_string())?;
    let params = Params {
        volume_params: vp,
        ..Params::default()
    };
    let root = if opts.root == 0 { ROOT } else { opts.root };
    let adapter = Adapter::new(fs, root, opts.read_only)?;
    FileSystem::start(params, mp.as_deref(), adapter)
        .map(Mounted)
        .map_err(|s| format!("挂载失败，状态 {s:#010x}（是否已安装 WinFsp？盘符是否已被占用？）"))
}
