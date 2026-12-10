//! 元数据库（SQLite）。访问集中在这里和数据层的少数几处。
//!
//! 单进程写入：所有语句通过同一个连接串行执行。

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS params(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS blobs(
    blob_id BLOB PRIMARY KEY,
    length INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    delete_started_at INTEGER
);
CREATE TABLE IF NOT EXISTS slices(
    blob_id BLOB NOT NULL,
    tile_idx INTEGER NOT NULL,
    blob_offset INTEGER NOT NULL,
    length INTEGER NOT NULL,
    object_id BLOB NOT NULL,
    object_offset INTEGER NOT NULL,
    seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS slices_by_tile ON slices(blob_id, tile_idx, seq);
CREATE INDEX IF NOT EXISTS slices_by_object ON slices(object_id);
CREATE TABLE IF NOT EXISTS tile_state(
    blob_id BLOB NOT NULL,
    tile_idx INTEGER NOT NULL,
    version INTEGER NOT NULL,
    last_write INTEGER NOT NULL,
    PRIMARY KEY(blob_id, tile_idx)
);
CREATE TABLE IF NOT EXISTS objects(
    object_id BLOB PRIMARY KEY,
    size INTEGER NOT NULL,
    stored_size INTEGER NOT NULL,
    checksum INTEGER NOT NULL,
    codec TEXT NOT NULL,
    key_id TEXT,
    live_bytes INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS replicas(
    object_id BLOB NOT NULL,
    location_id BLOB NOT NULL,
    expire_at INTEGER,
    PRIMARY KEY(object_id, location_id)
);
CREATE TABLE IF NOT EXISTS locations(
    location_id BLOB PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    driver TEXT NOT NULL,
    config TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    tags TEXT NOT NULL DEFAULT '',
    intent TEXT NOT NULL DEFAULT 'enabled'
);
CREATE TABLE IF NOT EXISTS inodes(
    ino INTEGER PRIMARY KEY AUTOINCREMENT,
    kind INTEGER NOT NULL,
    mode INTEGER NOT NULL,
    uid INTEGER NOT NULL,
    gid INTEGER NOT NULL,
    atime INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    ctime INTEGER NOT NULL,
    nlink INTEGER NOT NULL,
    parent INTEGER NOT NULL DEFAULT 0,
    blob_id BLOB,
    target TEXT
);
CREATE TABLE IF NOT EXISTS dentries(
    parent INTEGER NOT NULL,
    name TEXT NOT NULL,
    ino INTEGER NOT NULL,
    PRIMARY KEY(parent, name)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS dentries_ino ON dentries(ino);
CREATE TABLE IF NOT EXISTS xattrs(
    ino INTEGER NOT NULL,
    name TEXT NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(ino, name)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS gc_queue(
    object_id BLOB NOT NULL,
    location_id BLOB NOT NULL,
    due_at INTEGER NOT NULL,
    claimed INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(object_id, location_id)
);
";

pub struct Meta {
    conn: Mutex<Connection>,
}

impl Meta {
    pub fn open_memory() -> Result<Self, DataError> {
        Self::setup(Connection::open_in_memory()?)
    }

    pub fn open(path: &Path) -> Result<Self, DataError> {
        Self::setup(Connection::open(path)?)
    }

    fn setup(conn: Connection) -> Result<Self, DataError> {
        // 内存数据库不支持 WAL，这条对它是空操作。
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// 把元数据库的一致快照写到 `dest`（不能已存在）。可以在使用中进行：
    /// 备份期间其他操作会等待，备份完成的文件是一个完整可用的数据库。
    pub fn backup_to(&self, dest: &Path) -> Result<(), DataError> {
        if dest.exists() {
            return Err(DataError::Meta(format!(
                "{} 已存在，不覆盖",
                dest.display()
            )));
        }
        let result = self.with(|c| {
            let mut out = Connection::open(dest)?;
            {
                let b = rusqlite::backup::Backup::new(c, &mut out)?;
                b.run_to_completion(256, std::time::Duration::from_millis(0), None)?;
            }
            let check: String = out.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            if check != "ok" {
                return Err(DataError::Meta(format!("备份没有通过完整性检查：{check}")));
            }
            Ok(())
        });
        if result.is_err() {
            let _ = std::fs::remove_file(dest);
        }
        result
    }

    /// 检查 `path` 是不是一个完整的元数据库：能打开、通过完整性检查、已经创建过文件系统。
    pub fn verify(path: &Path) -> Result<(), DataError> {
        let c = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let check: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .map_err(|e| DataError::Meta(format!("不是有效的元数据库：{e}")))?;
        if check != "ok" {
            return Err(DataError::Meta(format!("完整性检查失败：{check}")));
        }
        let has: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM params WHERE key='tile_size'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| DataError::Meta(format!("不是文件系统的元数据库：{e}")))?;
        if has == 0 {
            return Err(DataError::Meta("还没有创建过文件系统".into()));
        }
        Ok(())
    }

    /// 在连接上执行一段操作。需要事务的由调用方自己开。
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let mut conn: MutexGuard<'_, Connection> = self.conn.lock().unwrap();
        f(&mut conn)
    }

    /// 写入创建文件系统时定下、之后不可改的参数。已经写过则返回错误。
    pub fn init_tile_size(&self, tile_size: u64) -> Result<(), DataError> {
        self.with(|c| {
            let n = c.execute(
                "INSERT OR IGNORE INTO params(key, value) VALUES('tile_size', ?1)",
                params![tile_size.to_string()],
            )?;
            if n == 0 {
                return Err(DataError::Meta("参数已经初始化".into()));
            }
            Ok(())
        })
    }

    pub fn tile_size(&self) -> Result<Option<u64>, DataError> {
        self.with(|c| {
            let v: Option<String> = c
                .query_row("SELECT value FROM params WHERE key='tile_size'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            match v {
                None => Ok(None),
                Some(s) => s
                    .parse()
                    .map(Some)
                    .map_err(|_| DataError::Meta(format!("tile_size 不是整数：{s}"))),
            }
        })
    }
}
