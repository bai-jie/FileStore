//! 改变目录树的操作：创建、链接、删除、改名、读目录、改属性。

use rusqlite::{Connection, params};

use super::{
    Attr, Ctx, DirEntry, EXEC_MASK, Fs, FsError, Ino, Inode, Kind, MAX_SYMLINK, READ_MASK, ROOT,
    RenameFlags, SetAttr, WRITE_MASK, allowed, check_name, dentry, load, require,
};
use crate::clock::Timestamp;
use crate::data::DataError;

fn touch_dir(tx: &Connection, ino: Ino, now: Timestamp) -> Result<(), FsError> {
    tx.execute(
        "UPDATE inodes SET mtime=?1, ctime=?1 WHERE ino=?2",
        params![now.0 as i64, ino as i64],
    )?;
    Ok(())
}

fn touch_ctime(tx: &Connection, ino: Ino, now: Timestamp) -> Result<(), FsError> {
    tx.execute(
        "UPDATE inodes SET ctime=?1 WHERE ino=?2",
        params![now.0 as i64, ino as i64],
    )?;
    Ok(())
}

fn add_nlink(tx: &Connection, ino: Ino, delta: i64) -> Result<(), FsError> {
    tx.execute(
        "UPDATE inodes SET nlink = nlink + ?1 WHERE ino=?2",
        params![delta, ino as i64],
    )?;
    Ok(())
}

/// 删除 `victim` 时，带粘滞位的目录只允许目录属主、文件属主和超级用户。
fn sticky_ok(ctx: &Ctx, dir: &Inode, victim: &Inode) -> bool {
    dir.mode & 0o1000 == 0 || ctx.uid == 0 || ctx.uid == dir.uid || ctx.uid == victim.uid
}

fn require_dir(c: &Connection, ino: Ino) -> Result<Inode, FsError> {
    let n = require(c, ino)?;
    if n.kind != Kind::Dir {
        return Err(FsError::NotDir);
    }
    Ok(n)
}

/// `node` 是否在 `ancestor` 的子树里（含它自己）。
fn within(c: &Connection, mut node: Ino, ancestor: Ino) -> Result<bool, FsError> {
    loop {
        if node == ancestor {
            return Ok(true);
        }
        if node == ROOT {
            return Ok(false);
        }
        node = require(c, node)?.parent;
    }
}

fn is_empty_dir(c: &Connection, ino: Ino) -> Result<bool, FsError> {
    let any = c.query_row(
        "SELECT 1 FROM dentries WHERE parent=?1 LIMIT 1",
        params![ino as i64],
        |_| Ok(()),
    );
    match any {
        Ok(()) => Ok(false),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

impl Fs {
    pub fn lookup(&self, ctx: &Ctx, parent: Ino, name: &str) -> Result<Attr, FsError> {
        let node = self.read_conn(|c| {
            let dir = require_dir(c, parent)?;
            if !allowed(ctx, &dir, EXEC_MASK) {
                return Err(FsError::Access);
            }
            match name {
                "." => Ok(dir),
                ".." => require(c, if parent == ROOT { ROOT } else { dir.parent }),
                _ => {
                    if name.len() > super::MAX_NAME {
                        return Err(FsError::NameTooLong);
                    }
                    let ino = dentry(c, parent, name)?.ok_or(FsError::NotFound)?;
                    require(c, ino)
                }
            }
        })?;
        self.attr_of(&node)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_node(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        kind: Kind,
        mode: u16,
        umask: u16,
        target: Option<&str>,
        rdev: u32,
    ) -> Result<Attr, FsError> {
        check_name(name)?;
        // 先在数据层创建 blob，再把它写进 inode；中间失败时尽量删掉。
        let blob = if kind == Kind::File {
            Some(self.data.create()?)
        } else {
            None
        };
        let now = self.now();
        let result = self.txn(|tx| {
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            if dir.nlink == 0 {
                return Err(FsError::NotFound);
            }
            if dentry(tx, parent, name)?.is_some() {
                return Err(FsError::Exists);
            }
            let setgid = dir.mode & 0o2000 != 0;
            let gid = if setgid { dir.gid } else { ctx.gid };
            let mut mode = if kind == Kind::Symlink { 0o777 } else { mode & !umask & 0o7777 };
            if kind == Kind::Dir && setgid {
                mode |= 0o2000;
            }
            let nlink = if kind == Kind::Dir { 2 } else { 1 };
            tx.execute(
                "INSERT INTO inodes(kind, mode, uid, gid, atime, mtime, ctime, nlink, parent, blob_id, target, rdev)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?5, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    kind.code(),
                    mode as i64,
                    ctx.uid as i64,
                    gid as i64,
                    now.0 as i64,
                    nlink,
                    if kind == Kind::Dir { parent as i64 } else { 0 },
                    blob.map(|b| b.0.to_vec()),
                    target,
                    rdev as i64
                ],
            )?;
            let ino = tx.last_insert_rowid() as u64;
            tx.execute(
                "INSERT INTO dentries(parent, name, ino) VALUES(?1, ?2, ?3)",
                params![parent as i64, name, ino as i64],
            )?;
            if kind == Kind::Dir {
                add_nlink(tx, parent, 1)?;
            }
            touch_dir(tx, parent, now)?;
            require(tx, ino)
        });
        match result {
            Ok(node) => self.attr_of(&node),
            Err(e) => {
                if let Some(b) = blob {
                    let _ = self.data.delete(b);
                }
                Err(e)
            }
        }
    }

    /// 创建特殊文件（管道、套接字、字符设备、块设备）。设备文件需要超级用户。
    #[allow(clippy::too_many_arguments)]
    /// 目录的上一级（根的上一级是它自己）；不检查权限。
    pub fn parent_of_dir(&self, ino: Ino) -> Result<Ino, FsError> {
        self.read_conn(|c| {
            let n = require(c, ino)?;
            Ok(if ino == ROOT { ROOT } else { n.parent })
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        kind: Kind,
        mode: u16,
        umask: u16,
        rdev: u32,
    ) -> Result<Attr, FsError> {
        match kind {
            Kind::Fifo | Kind::Socket => {}
            Kind::CharDev | Kind::BlockDev if ctx.uid == 0 => {}
            Kind::CharDev | Kind::BlockDev => return Err(FsError::Perm),
            _ => return Err(FsError::Invalid),
        }
        self.create_node(ctx, parent, name, kind, mode, umask, None, rdev)
    }

    pub fn mkdir(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        mode: u16,
        umask: u16,
    ) -> Result<Attr, FsError> {
        self.create_node(ctx, parent, name, Kind::Dir, mode, umask, None, 0)
    }

    /// 创建普通文件。创建之后需要读写时再调用 `open`。
    pub fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        mode: u16,
        umask: u16,
    ) -> Result<Attr, FsError> {
        self.create_node(ctx, parent, name, Kind::File, mode, umask, None, 0)
    }

    pub fn symlink(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &str,
        target: &str,
    ) -> Result<Attr, FsError> {
        if target.is_empty() {
            return Err(FsError::Invalid);
        }
        if target.len() > MAX_SYMLINK {
            return Err(FsError::NameTooLong);
        }
        self.create_node(ctx, parent, name, Kind::Symlink, 0o777, 0, Some(target), 0)
    }

    pub fn readlink(&self, ino: Ino) -> Result<String, FsError> {
        let node = self.read_conn(|c| require(c, ino))?;
        match (node.kind, node.target) {
            (Kind::Symlink, Some(t)) => Ok(t),
            _ => Err(FsError::Invalid),
        }
    }

    /// 给已有的非目录再加一个名字。
    pub fn link(&self, ctx: &Ctx, ino: Ino, parent: Ino, name: &str) -> Result<Attr, FsError> {
        check_name(name)?;
        let now = self.now();
        let node = self.txn(|tx| {
            let node = require(tx, ino)?;
            if node.kind == Kind::Dir {
                return Err(FsError::Perm);
            }
            // 链接数已经是 0 的（等着最后一个句柄关闭的孤儿）不能复活。
            if node.nlink == 0 {
                return Err(FsError::NotFound);
            }
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            if dentry(tx, parent, name)?.is_some() {
                return Err(FsError::Exists);
            }
            tx.execute(
                "INSERT INTO dentries(parent, name, ino) VALUES(?1, ?2, ?3)",
                params![parent as i64, name, ino as i64],
            )?;
            add_nlink(tx, ino, 1)?;
            touch_ctime(tx, ino, now)?;
            touch_dir(tx, parent, now)?;
            require(tx, ino)
        })?;
        self.attr_of(&node)
    }

    pub fn unlink(&self, ctx: &Ctx, parent: Ino, name: &str) -> Result<(), FsError> {
        check_name(name)?;
        let now = self.now();
        let ino = self.txn(|tx| {
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            let ino = dentry(tx, parent, name)?.ok_or(FsError::NotFound)?;
            let node = require(tx, ino)?;
            if node.kind == Kind::Dir {
                return Err(FsError::IsDir);
            }
            if !sticky_ok(ctx, &dir, &node) {
                return Err(FsError::Perm);
            }
            tx.execute(
                "DELETE FROM dentries WHERE parent=?1 AND name=?2",
                params![parent as i64, name],
            )?;
            add_nlink(tx, ino, -1)?;
            touch_ctime(tx, ino, now)?;
            touch_dir(tx, parent, now)?;
            Ok(ino)
        })?;
        self.maybe_purge(ino)
    }

    pub fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &str) -> Result<(), FsError> {
        check_name(name)?;
        let now = self.now();
        let ino = self.txn(|tx| {
            let dir = require_dir(tx, parent)?;
            if !allowed(ctx, &dir, WRITE_MASK | EXEC_MASK) {
                return Err(FsError::Access);
            }
            let ino = dentry(tx, parent, name)?.ok_or(FsError::NotFound)?;
            let node = require(tx, ino)?;
            if node.kind != Kind::Dir {
                return Err(FsError::NotDir);
            }
            if !sticky_ok(ctx, &dir, &node) {
                return Err(FsError::Perm);
            }
            if !is_empty_dir(tx, ino)? {
                return Err(FsError::NotEmpty);
            }
            tx.execute(
                "DELETE FROM dentries WHERE parent=?1 AND name=?2",
                params![parent as i64, name],
            )?;
            tx.execute(
                "UPDATE inodes SET nlink=0 WHERE ino=?1",
                params![ino as i64],
            )?;
            add_nlink(tx, parent, -1)?;
            touch_dir(tx, parent, now)?;
            Ok(ino)
        })?;
        self.maybe_purge(ino)
    }

    pub fn rename(
        &self,
        ctx: &Ctx,
        src_parent: Ino,
        src_name: &str,
        dst_parent: Ino,
        dst_name: &str,
        flags: RenameFlags,
    ) -> Result<(), FsError> {
        check_name(src_name)?;
        check_name(dst_name)?;
        if flags.no_replace && flags.exchange {
            return Err(FsError::Invalid);
        }
        // 覆盖已存在的目标之前，先把源文件的数据刷出去，避免崩溃后目标变成空文件。
        if !flags.exchange && !flags.no_replace {
            let blob = self.read_conn(|c| {
                let Some(s) = dentry(c, src_parent, src_name)? else {
                    return Ok(None);
                };
                if dentry(c, dst_parent, dst_name)?.is_none() {
                    return Ok(None);
                }
                Ok(load(c, s)?.and_then(|n| n.blob))
            })?;
            if let Some(b) = blob {
                match self.data.flush(b) {
                    Ok(()) | Err(DataError::BlobNotFound) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let now = self.now();
        let removed = self.txn(|tx| {
            let sp = require_dir(tx, src_parent)?;
            let dp = require_dir(tx, dst_parent)?;
            for d in [&sp, &dp] {
                if !allowed(ctx, d, WRITE_MASK | EXEC_MASK) {
                    return Err(FsError::Access);
                }
            }
            let src_ino = dentry(tx, src_parent, src_name)?.ok_or(FsError::NotFound)?;
            let src = require(tx, src_ino)?;
            if src_parent == dst_parent && src_name == dst_name {
                return Ok(None);
            }
            if !sticky_ok(ctx, &sp, &src) {
                return Err(FsError::Perm);
            }
            let dst = match dentry(tx, dst_parent, dst_name)? {
                Some(i) => Some(require(tx, i)?),
                None => None,
            };
            if flags.exchange {
                let dst = dst.ok_or(FsError::NotFound)?;
                if !sticky_ok(ctx, &dp, &dst) {
                    return Err(FsError::Perm);
                }
                if src.kind == Kind::Dir && within(tx, dst_parent, src.ino)? {
                    return Err(FsError::Invalid);
                }
                if dst.kind == Kind::Dir && within(tx, src_parent, dst.ino)? {
                    return Err(FsError::Invalid);
                }
                tx.execute(
                    "UPDATE dentries SET ino=?1 WHERE parent=?2 AND name=?3",
                    params![dst.ino as i64, src_parent as i64, src_name],
                )?;
                tx.execute(
                    "UPDATE dentries SET ino=?1 WHERE parent=?2 AND name=?3",
                    params![src.ino as i64, dst_parent as i64, dst_name],
                )?;
                if src.kind == Kind::Dir {
                    tx.execute(
                        "UPDATE inodes SET parent=?1 WHERE ino=?2",
                        params![dst_parent as i64, src.ino as i64],
                    )?;
                    add_nlink(tx, src_parent, -1)?;
                    add_nlink(tx, dst_parent, 1)?;
                }
                if dst.kind == Kind::Dir {
                    tx.execute(
                        "UPDATE inodes SET parent=?1 WHERE ino=?2",
                        params![src_parent as i64, dst.ino as i64],
                    )?;
                    add_nlink(tx, dst_parent, -1)?;
                    add_nlink(tx, src_parent, 1)?;
                }
                touch_ctime(tx, src.ino, now)?;
                touch_ctime(tx, dst.ino, now)?;
                touch_dir(tx, src_parent, now)?;
                touch_dir(tx, dst_parent, now)?;
                return Ok(None);
            }
            if src.kind == Kind::Dir && within(tx, dst_parent, src.ino)? {
                return Err(FsError::Invalid);
            }
            let mut removed = None;
            if let Some(d) = dst {
                if flags.no_replace {
                    return Err(FsError::Exists);
                }
                // 两个名字指向同一个 inode：什么都不做。
                if d.ino == src.ino {
                    return Ok(None);
                }
                if !sticky_ok(ctx, &dp, &d) {
                    return Err(FsError::Perm);
                }
                match (src.kind == Kind::Dir, d.kind == Kind::Dir) {
                    (true, false) => return Err(FsError::NotDir),
                    (false, true) => return Err(FsError::IsDir),
                    (true, true) if !is_empty_dir(tx, d.ino)? => return Err(FsError::NotEmpty),
                    _ => {}
                }
                tx.execute(
                    "DELETE FROM dentries WHERE parent=?1 AND name=?2",
                    params![dst_parent as i64, dst_name],
                )?;
                if d.kind == Kind::Dir {
                    tx.execute(
                        "UPDATE inodes SET nlink=0 WHERE ino=?1",
                        params![d.ino as i64],
                    )?;
                    add_nlink(tx, dst_parent, -1)?;
                } else {
                    add_nlink(tx, d.ino, -1)?;
                    touch_ctime(tx, d.ino, now)?;
                }
                removed = Some(d.ino);
            }
            tx.execute(
                "UPDATE dentries SET parent=?1, name=?2 WHERE parent=?3 AND name=?4",
                params![dst_parent as i64, dst_name, src_parent as i64, src_name],
            )?;
            if src.kind == Kind::Dir {
                tx.execute(
                    "UPDATE inodes SET parent=?1 WHERE ino=?2",
                    params![dst_parent as i64, src.ino as i64],
                )?;
                add_nlink(tx, src_parent, -1)?;
                add_nlink(tx, dst_parent, 1)?;
            }
            touch_ctime(tx, src.ino, now)?;
            touch_dir(tx, src_parent, now)?;
            touch_dir(tx, dst_parent, now)?;
            Ok(removed)
        })?;
        if let Some(ino) = removed {
            self.maybe_purge(ino)?;
        }
        Ok(())
    }

    /// 读目录：按名字排序，返回名字大于 `after` 的最多 `limit` 项（不含 `.` 和 `..`）。
    pub fn readdir(
        &self,
        ctx: &Ctx,
        ino: Ino,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, FsError> {
        self.read_conn(|c| {
            let dir = require_dir(c, ino)?;
            if !allowed(ctx, &dir, READ_MASK) {
                return Err(FsError::Access);
            }
            let mut stmt = c.prepare(
                "SELECT d.name, d.ino, i.kind FROM dentries d JOIN inodes i ON i.ino = d.ino
                 WHERE d.parent=?1 AND d.name > ?2 ORDER BY d.name LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![ino as i64, after.unwrap_or(""), limit as i64],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )?;
            let mut v = Vec::new();
            for row in rows {
                let (name, ino, kind) = row?;
                v.push(DirEntry {
                    name,
                    ino: ino as u64,
                    kind: Kind::from_code(kind)?,
                });
            }
            Ok(v)
        })
    }

    pub fn setattr(&self, ctx: &Ctx, ino: Ino, set: &SetAttr) -> Result<Attr, FsError> {
        let now = self.now();
        let (node, truncate) = self.txn(|tx| {
            let node = require(tx, ino)?;
            let owner = ctx.uid == 0 || ctx.uid == node.uid;
            if let Some(mode) = set.mode {
                if !owner {
                    return Err(FsError::Perm);
                }
                tx.execute(
                    "UPDATE inodes SET mode=?1 WHERE ino=?2",
                    params![(mode & 0o7777) as i64, ino as i64],
                )?;
            }
            if set.uid.is_some_and(|u| u != node.uid) && ctx.uid != 0 {
                return Err(FsError::Perm);
            }
            if let Some(g) = set.gid
                && g != node.gid
                && ctx.uid != 0
                && !(owner && ctx.in_group(g))
            {
                return Err(FsError::Perm);
            }
            if set.uid.is_some() || set.gid.is_some() {
                tx.execute(
                    "UPDATE inodes SET uid=?1, gid=?2 WHERE ino=?3",
                    params![
                        set.uid.unwrap_or(node.uid) as i64,
                        set.gid.unwrap_or(node.gid) as i64,
                        ino as i64
                    ],
                )?;
                if node.kind != Kind::Dir && ctx.uid != 0 {
                    tx.execute(
                        "UPDATE inodes SET mode = mode & ?1 WHERE ino=?2",
                        params![!0o6000i64 & 0o7777, ino as i64],
                    )?;
                }
            }
            if set.atime.is_some() || set.mtime.is_some() {
                if !owner {
                    if set.times_now && allowed(ctx, &node, WRITE_MASK) {
                        // 没有所有权，但有写权限：只允许设成现在。
                    } else if set.times_now {
                        return Err(FsError::Access);
                    } else {
                        return Err(FsError::Perm);
                    }
                }
                if let Some(t) = set.atime {
                    tx.execute(
                        "UPDATE inodes SET atime=?1 WHERE ino=?2",
                        params![t.0 as i64, ino as i64],
                    )?;
                }
                if let Some(t) = set.mtime {
                    tx.execute(
                        "UPDATE inodes SET mtime=?1 WHERE ino=?2",
                        params![t.0 as i64, ino as i64],
                    )?;
                }
            }
            let mut truncate = None;
            if let Some(size) = set.size {
                match node.kind {
                    Kind::Dir => return Err(FsError::IsDir),
                    Kind::Symlink | Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => {
                        return Err(FsError::Invalid);
                    }
                    Kind::File => {}
                }
                if !set.opened_for_write && !allowed(ctx, &node, WRITE_MASK) {
                    return Err(FsError::Access);
                }
                truncate = node.blob.map(|b| (b, size));
                tx.execute(
                    "UPDATE inodes SET mtime=?1 WHERE ino=?2",
                    params![now.0 as i64, ino as i64],
                )?;
            }
            touch_ctime(tx, ino, now)?;
            Ok((require(tx, ino)?, truncate))
        })?;
        if let Some((blob, size)) = truncate {
            self.data.truncate(blob, size)?;
        }
        self.attr_of(&node)
    }
}
