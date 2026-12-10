//! 元数据库（SQLite）。访问集中在这里和数据层的少数几处。
//!
//! 单进程写入：所有语句通过同一个连接串行执行。

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params};

use crate::data::DataError;

/// 元数据库的结构版本。改了表结构就加一，并在 `migrate` 里加上从上一版升级的步骤。
pub const SCHEMA_VERSION: i64 = 2;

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
    target TEXT,
    rdev INTEGER NOT NULL DEFAULT 0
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

/// 从 `from` 版本逐版升级到当前版本；全新的库 `from` 是 0，建表已经是最新结构。
fn migrate(conn: &Connection, from: i64) -> Result<(), DataError> {
    // 版本 2：inode 增加设备号，用来支持设备文件。
    if from == 1 {
        let has: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('inodes') WHERE name='rdev'",
            [],
            |r| r.get(0),
        )?;
        if has == 0 {
            conn.execute_batch("ALTER TABLE inodes ADD COLUMN rdev INTEGER NOT NULL DEFAULT 0")?;
        }
    }
    conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION}"))?;
    Ok(())
}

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
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        let existing: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='params'",
            [],
            |r| r.get(0),
        )?;
        if version > SCHEMA_VERSION {
            return Err(DataError::Meta(format!(
                "元数据库是更新的版本创建的（结构版本 {version}，本程序支持到 {SCHEMA_VERSION}），请升级程序"
            )));
        }
        // 没有版本号但已有表：第一版之前创建的，结构就是版本 1。
        let from = if existing > 0 && version == 0 {
            1
        } else {
            version
        };
        conn.execute_batch(SCHEMA)?;
        migrate(&conn, from)?;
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

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn a_version_1_database_is_upgraded_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            // 版本 1 的 inodes 表：没有 rdev。
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE params(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 CREATE TABLE inodes(ino INTEGER PRIMARY KEY AUTOINCREMENT, kind INTEGER NOT NULL,
                   mode INTEGER NOT NULL, uid INTEGER NOT NULL, gid INTEGER NOT NULL,
                   atime INTEGER NOT NULL, mtime INTEGER NOT NULL, ctime INTEGER NOT NULL,
                   nlink INTEGER NOT NULL, parent INTEGER NOT NULL DEFAULT 0, blob_id BLOB, target TEXT);
                 INSERT INTO inodes(kind, mode, uid, gid, atime, mtime, ctime, nlink) VALUES(1, 420, 0, 0, 1, 1, 1, 1);
                 PRAGMA user_version=1;",
            )
            .unwrap();
        }
        let m = Meta::open(&path).unwrap();
        let (v, rdev): (i64, i64) = m
            .with(|c| {
                Ok((
                    c.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                    c.query_row("SELECT rdev FROM inodes", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!((v, rdev), (SCHEMA_VERSION, 0));
    }

    #[test]
    fn new_databases_get_the_current_version_and_newer_ones_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.db");
        {
            let m = Meta::open(&path).unwrap();
            let v: i64 = m
                .with(|c| Ok(c.query_row("PRAGMA user_version", [], |r| r.get(0))?))
                .unwrap();
            assert_eq!(v, SCHEMA_VERSION);
        }
        // 没有版本号的旧库按版本 1 接受。
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA user_version=0").unwrap();
        }
        Meta::open(&path).unwrap();
        // 更新的版本创建的库拒绝打开，并且不改动它。
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(&format!("PRAGMA user_version={}", SCHEMA_VERSION + 1))
                .unwrap();
        }
        let err = match Meta::open(&path) {
            Ok(_) => panic!("应该拒绝"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("更新的版本"), "{err}");
        let c = Connection::open(&path).unwrap();
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION + 1);
    }
}
