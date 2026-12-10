//! 命名层：inode、目录项、属性、权限、扩展属性、打开的文件。设计见命名层文档。
//!
//! 每个修改元数据的操作在一个元数据库事务里完成。加锁顺序：打开文件表的锁，然后元数据库；
//! 不在持有元数据库连接时去取打开文件表的锁。

mod error;
mod ops;
pub mod path;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::clock::{Clock, Timestamp};
use crate::data::{BlobId, DataError, DataLayer};
use crate::meta::Meta;

pub use error::FsError;

pub type Ino = u64;
pub const ROOT: Ino = 1;
pub const MAX_NAME: usize = 255;
pub const MAX_SYMLINK: usize = 4096;
const MAX_XATTR_VALUE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Fifo,
    Socket,
    CharDev,
    BlockDev,
}

impl Kind {
    fn code(self) -> i64 {
        match self {
            Kind::File => 1,
            Kind::Dir => 2,
            Kind::Symlink => 3,
            Kind::Fifo => 4,
            Kind::Socket => 5,
            Kind::CharDev => 6,
            Kind::BlockDev => 7,
        }
    }

    fn from_code(c: i64) -> Result<Kind, FsError> {
        match c {
            1 => Ok(Kind::File),
            2 => Ok(Kind::Dir),
            3 => Ok(Kind::Symlink),
            4 => Ok(Kind::Fifo),
            5 => Ok(Kind::Socket),
            6 => Ok(Kind::CharDev),
            7 => Ok(Kind::BlockDev),
            _ => Err(FsError::Meta(format!("未知的 inode 类型 {c}"))),
        }
    }
}

/// 调用方的身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ctx {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
}

impl Ctx {
    pub fn root() -> Self {
        Ctx {
            uid: 0,
            gid: 0,
            groups: vec![],
        }
    }

    pub fn user(uid: u32, gid: u32) -> Self {
        Ctx {
            uid,
            gid,
            groups: vec![],
        }
    }

    fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attr {
    /// 设备文件的设备号，其他类型是 0。
    pub rdev: u32,
    pub ino: Ino,
    pub kind: Kind,
    /// 权限位，含 setuid、setgid、粘滞位（0o7777）。
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    pub nlink: u32,
    /// 普通文件是内容长度；目录和符号链接是 0 或目标长度。
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub ino: Ino,
    pub kind: Kind,
}

#[derive(Clone, Debug, Default)]
pub struct SetAttr {
    /// 通过已经打开且可写的句柄截断：打开时已经检查过权限，这里不再检查。
    pub opened_for_write: bool,
    /// 时间都是“现在”（touch 之类）：有写权限就可以，不必是所有者。
    pub times_now: bool,
    pub mode: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<Timestamp>,
    pub mtime: Option<Timestamp>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenameFlags {
    /// 目标必须不存在。
    pub no_replace: bool,
    /// 两个名字互换，都必须存在。
    pub exchange: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XattrFlag {
    /// 有则覆盖，没有就新建。
    Any,
    /// 必须是新建。
    Create,
    /// 必须已存在。
    Replace,
}

pub(crate) struct Inode {
    pub ino: Ino,
    pub kind: Kind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub atime: Timestamp,
    pub mtime: Timestamp,
    pub ctime: Timestamp,
    pub nlink: u32,
    pub parent: Ino,
    pub blob: Option<BlobId>,
    pub target: Option<String>,
    pub rdev: u32,
}

const INODE_COLS: &str =
    "ino, kind, mode, uid, gid, atime, mtime, ctime, nlink, parent, blob_id, target, rdev";

pub(crate) fn load(c: &Connection, ino: Ino) -> Result<Option<Inode>, FsError> {
    let row = c
        .query_row(
            &format!("SELECT {INODE_COLS} FROM inodes WHERE ino=?1"),
            params![ino as i64],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<Vec<u8>>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, i64>(12)?,
                ))
            },
        )
        .optional()?;
    let Some((ino, kind, mode, uid, gid, at, mt, ct, nlink, parent, blob, target, rdev)) = row
    else {
        return Ok(None);
    };
    let blob = match blob {
        Some(b) => Some(BlobId(
            b.try_into()
                .map_err(|_| FsError::Meta("blob id 长度不对".into()))?,
        )),
        None => None,
    };
    Ok(Some(Inode {
        ino: ino as u64,
        kind: Kind::from_code(kind)?,
        mode: mode as u16,
        uid: uid as u32,
        gid: gid as u32,
        atime: Timestamp(at as u64),
        mtime: Timestamp(mt as u64),
        ctime: Timestamp(ct as u64),
        nlink: nlink as u32,
        parent: parent as u64,
        blob,
        target,
        rdev: rdev as u32,
    }))
}

pub(crate) fn require(c: &Connection, ino: Ino) -> Result<Inode, FsError> {
    load(c, ino)?.ok_or(FsError::NotFound)
}

pub(crate) fn dentry(c: &Connection, parent: Ino, name: &str) -> Result<Option<Ino>, FsError> {
    Ok(c.query_row(
        "SELECT ino FROM dentries WHERE parent=?1 AND name=?2",
        params![parent as i64, name],
        |r| r.get::<_, i64>(0),
    )
    .optional()?
    .map(|i| i as u64))
}

pub(crate) const READ_MASK: u8 = 4;
pub(crate) const WRITE_MASK: u8 = 2;
pub(crate) const EXEC_MASK: u8 = 1;

/// 按权限位检查。`mask` 是要求的 读(4)/写(2)/执行(1) 的组合。
pub(crate) fn allowed(ctx: &Ctx, node: &Inode, mask: u8) -> bool {
    if ctx.uid == 0 {
        // 超级用户不受读写限制；执行要求至少有一个执行位（目录除外）。
        return mask & EXEC_MASK == 0 || node.kind == Kind::Dir || node.mode & 0o111 != 0;
    }
    let shift = if ctx.uid == node.uid {
        6
    } else if ctx.in_group(node.gid) {
        3
    } else {
        0
    };
    let have = ((node.mode >> shift) & 7) as u8;
    have & mask == mask
}

pub(crate) fn check_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(FsError::Invalid);
    }
    if name.len() > MAX_NAME {
        return Err(FsError::NameTooLong);
    }
    Ok(())
}

#[derive(Default)]
struct OpenState {
    count: usize,
    /// 还没写进元数据库的修改时间。
    dirty_time: Option<Timestamp>,
}

/// 创建根目录（已存在则不动）。文件系统创建时用创建者的身份调用，
/// 这样创建者挂载之后能直接在根目录下写入。
pub fn init_root(meta: &Meta, uid: u32, gid: u32, now: Timestamp) -> Result<(), FsError> {
    meta.with(|c| {
        c.execute(
            "INSERT OR IGNORE INTO inodes(ino, kind, mode, uid, gid, atime, mtime, ctime, nlink, parent)
             VALUES(1, 2, 493, ?1, ?2, ?3, ?3, ?3, 2, 1)",
            params![uid as i64, gid as i64, now.0 as i64],
        )?;
        Ok(())
    })?;
    Ok(())
}

pub struct Fs {
    pub(crate) meta: Arc<Meta>,
    pub(crate) data: Arc<DataLayer>,
    pub(crate) clock: Arc<dyn Clock>,
    open: Mutex<HashMap<Ino, OpenState>>,
}

impl Fs {
    /// 确保根目录存在，并回收上次遗留的孤儿 inode（链接数为 0 的）。
    pub fn new(
        meta: Arc<Meta>,
        data: Arc<DataLayer>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, FsError> {
        init_root(&meta, 0, 0, clock.now())?;
        let fs = Fs {
            meta,
            data,
            clock,
            open: Mutex::default(),
        };
        fs.purge_orphans()?;
        Ok(fs)
    }

    pub(crate) fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// 在一个事务里执行；返回 `Err` 则回滚。
    pub(crate) fn txn<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, FsError>,
    ) -> Result<T, FsError> {
        self.meta
            .with(|c| {
                let tx = c.transaction()?;
                let r = f(&tx);
                Ok(match r {
                    Ok(v) => tx.commit().map(|_| v).map_err(FsError::from),
                    Err(e) => Err(e),
                })
            })
            .map_err(FsError::from)?
    }

    pub(crate) fn read_conn<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, FsError>,
    ) -> Result<T, FsError> {
        self.meta.with(|c| Ok(f(c))).map_err(FsError::from)?
    }

    fn attr_of(&self, node: &Inode) -> Result<Attr, FsError> {
        let (length, mtime) = match node.kind {
            Kind::File => {
                let blob = node
                    .blob
                    .ok_or_else(|| FsError::Meta("文件没有 blob".into()))?;
                let len = match self.data.length(blob) {
                    Ok(l) => l,
                    // 记录指向不存在的 blob 是严重的不一致，由检查工具报告；这里当作空文件。
                    Err(DataError::BlobNotFound) => 0,
                    Err(e) => return Err(e.into()),
                };
                let dirty = self
                    .open
                    .lock()
                    .unwrap()
                    .get(&node.ino)
                    .and_then(|s| s.dirty_time);
                (len, dirty.map_or(node.mtime, |d| d.max(node.mtime)))
            }
            Kind::Symlink => (
                node.target.as_ref().map_or(0, |t| t.len() as u64),
                node.mtime,
            ),
            Kind::Dir | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                (0, node.mtime)
            }
        };
        Ok(Attr {
            ino: node.ino,
            kind: node.kind,
            mode: node.mode,
            uid: node.uid,
            gid: node.gid,
            atime: node.atime,
            mtime,
            ctime: node.ctime.max(mtime),
            nlink: node.nlink,
            rdev: node.rdev,
            length,
        })
    }

    /// 文件系统的容量：（总字节，可用字节，inode 数）。
    pub fn statfs(&self) -> Result<(u64, u64, u64), FsError> {
        let (total, free) = self.data.capacity();
        let inodes: i64 =
            self.read_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM inodes", [], |r| r.get(0))?))?;
        Ok((total, free, inodes as u64))
    }

    /// 刷出所有未提交的数据，返回失败的个数。
    pub fn flush_all(&self) -> usize {
        self.data.flush_all()
    }

    pub fn getattr(&self, ino: Ino) -> Result<Attr, FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        self.attr_of(&node)
    }

    // ---- 打开的文件 ----

    /// 打开普通文件，检查权限；每次打开都要对应一次 `close`。
    pub fn open(&self, ctx: &Ctx, ino: Ino, read: bool, write: bool) -> Result<(), FsError> {
        // 先持有打开文件表的锁再看 inode：回收孤儿时同样先取这把锁，
        // 所以要么这里看到 inode 已经没了，要么回收看到这次打开。
        let mut open = self.open.lock().unwrap();
        let node = self.read_conn(|c| require(c, ino))?;
        match node.kind {
            Kind::Dir => return Err(FsError::IsDir),
            Kind::Symlink | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                return Err(FsError::Invalid);
            }
            Kind::File => {}
        }
        let mask = if read { READ_MASK } else { 0 } | if write { WRITE_MASK } else { 0 };
        if !allowed(ctx, &node, mask) {
            return Err(FsError::Access);
        }
        open.entry(ino).or_default().count += 1;
        Ok(())
    }

    /// 关闭一次打开：最后一次关闭时写下修改时间，链接数为 0 的 inode 此时回收。
    pub fn close(&self, ino: Ino) -> Result<(), FsError> {
        let pending = {
            let mut open = self.open.lock().unwrap();
            let Some(st) = open.get_mut(&ino) else {
                return Ok(());
            };
            st.count = st.count.saturating_sub(1);
            if st.count == 0 {
                open.remove(&ino).and_then(|s| s.dirty_time)
            } else {
                None
            }
        };
        if let Some(t) = pending {
            self.persist_time(ino, t)?;
        }
        self.maybe_purge(ino)
    }

    fn persist_time(&self, ino: Ino, t: Timestamp) -> Result<(), FsError> {
        self.txn(|tx| {
            tx.execute(
                "UPDATE inodes SET mtime=MAX(mtime, ?1), ctime=MAX(ctime, ?1) WHERE ino=?2",
                params![t.0 as i64, ino as i64],
            )?;
            Ok(())
        })
    }

    fn file_blob(&self, ino: Ino) -> Result<(Inode, BlobId), FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        match node.kind {
            Kind::Dir => Err(FsError::IsDir),
            Kind::Symlink | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                Err(FsError::Invalid)
            }
            Kind::File => {
                let blob = node
                    .blob
                    .ok_or_else(|| FsError::Meta("文件没有 blob".into()))?;
                Ok((node, blob))
            }
        }
    }

    pub fn read(&self, ino: Ino, offset: u64, len: u64) -> Result<Vec<u8>, FsError> {
        let (_, blob) = self.file_blob(ino)?;
        Ok(self.data.read_at(blob, offset, len)?)
    }

    /// 写入。非超级用户写入带 setuid 或 setgid 位的文件会清除这两位。
    pub fn write(&self, ctx: &Ctx, ino: Ino, offset: u64, data: &[u8]) -> Result<(), FsError> {
        let (node, blob) = self.file_blob(ino)?;
        self.data.write_at(blob, offset, data)?;
        self.open.lock().unwrap().entry(ino).or_default().dirty_time = Some(self.now());
        if ctx.uid != 0 && node.mode & 0o6000 != 0 {
            self.txn(|tx| {
                tx.execute(
                    "UPDATE inodes SET mode = mode & ?1 WHERE ino=?2",
                    params![!0o6000i64 & 0o7777, ino as i64],
                )?;
                Ok(())
            })?;
        }
        Ok(())
    }

    /// 刷出数据并写下修改时间。接口层在关闭文件和 fsync 时调用。
    pub fn flush(&self, ino: Ino) -> Result<(), FsError> {
        let (_, blob) = self.file_blob(ino)?;
        // 先取走待写的修改时间，和数据的提交放进同一个事务（少一次落盘）；失败则放回去。
        let pending = self
            .open
            .lock()
            .unwrap()
            .get_mut(&ino)
            .and_then(|s| s.dirty_time.take());
        let result = match pending {
            Some(t) => self
                .data
                .flush_with(
                    blob,
                    Some(&move |tx: &rusqlite::Transaction<'_>| {
                        tx.execute(
                            "UPDATE inodes SET mtime=MAX(mtime, ?1), ctime=MAX(ctime, ?1) WHERE ino=?2",
                            params![t.0 as i64, ino as i64],
                        )?;
                        Ok(())
                    }),
                )
                .map(|_| ()),
            None => self.data.flush(blob),
        };
        let mut open = self.open.lock().unwrap();
        if let (Err(_), Some(t)) = (&result, pending) {
            let s = open.entry(ino).or_default();
            s.dirty_time = Some(s.dirty_time.map_or(t, |d| d.max(t)));
        }
        if open
            .get(&ino)
            .is_some_and(|s| s.count == 0 && s.dirty_time.is_none())
        {
            open.remove(&ino);
        }
        drop(open);
        result?;
        Ok(())
    }

    // ---- 回收 ----

    fn purge_orphans(&self) -> Result<(), FsError> {
        let orphans: Vec<Ino> = self.read_conn(|c| {
            let mut stmt = c.prepare("SELECT ino FROM inodes WHERE nlink=0")?;
            let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row? as u64);
            }
            Ok(v)
        })?;
        for ino in orphans {
            self.maybe_purge(ino)?;
        }
        Ok(())
    }

    /// 链接数为 0 且没有打开的句柄：删除 inode 记录和扩展属性，再删 blob。
    pub(crate) fn maybe_purge(&self, ino: Ino) -> Result<(), FsError> {
        let open = self.open.lock().unwrap();
        if open.get(&ino).is_some_and(|s| s.count > 0) {
            return Ok(());
        }
        let blob = self.txn(|tx| {
            let Some(node) = load(tx, ino)? else {
                return Ok(None);
            };
            if node.nlink != 0 {
                return Ok(None);
            }
            tx.execute("DELETE FROM xattrs WHERE ino=?1", params![ino as i64])?;
            tx.execute("DELETE FROM inodes WHERE ino=?1", params![ino as i64])?;
            Ok(node.blob)
        })?;
        drop(open);
        // 先删记录再删 blob：中间崩溃只会留下没人引用的 blob，不会有记录指向不存在的 blob。
        if let Some(b) = blob {
            match self.data.delete(b) {
                Ok(()) | Err(DataError::BlobNotFound) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    // ---- 扩展属性 ----

    fn xattr_name(name: &str) -> Result<(), FsError> {
        if name.is_empty() || name.contains('\0') {
            return Err(FsError::Invalid);
        }
        if name.len() > MAX_NAME {
            return Err(FsError::NameTooLong);
        }
        Ok(())
    }

    pub fn get_xattr(&self, ctx: &Ctx, ino: Ino, name: &str) -> Result<Vec<u8>, FsError> {
        Self::xattr_name(name)?;
        self.read_conn(|c| {
            let node = require(c, ino)?;
            if !allowed(ctx, &node, READ_MASK) {
                return Err(FsError::Access);
            }
            c.query_row(
                "SELECT value FROM xattrs WHERE ino=?1 AND name=?2",
                params![ino as i64, name],
                |r| r.get::<_, Vec<u8>>(0),
            )
            .optional()?
            .ok_or(FsError::NoAttr)
        })
    }

    pub fn set_xattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &str,
        value: &[u8],
        flag: XattrFlag,
    ) -> Result<(), FsError> {
        Self::xattr_name(name)?;
        if value.len() > MAX_XATTR_VALUE {
            return Err(FsError::Invalid);
        }
        let now = self.now().0 as i64;
        self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM xattrs WHERE ino=?1 AND name=?2",
                    params![ino as i64, name],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            match flag {
                XattrFlag::Create if exists => return Err(FsError::Exists),
                XattrFlag::Replace if !exists => return Err(FsError::NoAttr),
                _ => {}
            }
            tx.execute(
                "INSERT OR REPLACE INTO xattrs(ino, name, value) VALUES(?1, ?2, ?3)",
                params![ino as i64, name, value],
            )?;
            tx.execute(
                "UPDATE inodes SET ctime=?1 WHERE ino=?2",
                params![now, ino as i64],
            )?;
            Ok(())
        })
    }

    pub fn list_xattr(&self, ino: Ino) -> Result<Vec<String>, FsError> {
        self.read_conn(|c| {
            require(c, ino)?;
            let mut stmt = c.prepare("SELECT name FROM xattrs WHERE ino=?1 ORDER BY name")?;
            let rows = stmt.query_map(params![ino as i64], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
    }

    pub fn remove_xattr(&self, ctx: &Ctx, ino: Ino, name: &str) -> Result<(), FsError> {
        Self::xattr_name(name)?;
        let now = self.now().0 as i64;
        self.txn(|tx| {
            let node = require(tx, ino)?;
            if !allowed(ctx, &node, WRITE_MASK) {
                return Err(FsError::Access);
            }
            let n = tx.execute(
                "DELETE FROM xattrs WHERE ino=?1 AND name=?2",
                params![ino as i64, name],
            )?;
            if n == 0 {
                return Err(FsError::NoAttr);
            }
            tx.execute(
                "UPDATE inodes SET ctime=?1 WHERE ino=?2",
                params![now, ino as i64],
            )?;
            Ok(())
        })
    }
}
