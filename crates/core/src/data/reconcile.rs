//! 调和：让每个 object 的副本分布符合它所属 blob 的策略。
//!
//! 对每个 object：取策略和位置视图规划，向缺的位置复制，满足要求之后再删多余的副本。
//! 复制先登记再写入、提交时再撤销登记，崩溃或放弃留下的文件由待删除表回收，
//! 与刷出的写入是同一套保护。

use rusqlite::{OptionalExtension, params};

use super::{BlobId, DataError, DataLayer, to16, ts};
use crate::placement::plan;
use crate::storage::{LocationId, ObjectId};

/// 一次调和的统计。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// 检查了几个 object。
    pub checked: usize,
    /// 新建的副本数。
    pub copied: usize,
    /// 移除（交给待删除表）的多余副本数。
    pub removed: usize,
    /// 要求没有满足的 object 数（位置不够、离线、没有空间等）。
    pub unsatisfied: usize,
    /// 复制或检查时出错、留待下次重试的 object 数。
    pub failed: usize,
}

impl DataLayer {
    /// 调和所有 object。
    pub fn reconcile(&self) -> Result<ReconcileReport, DataError> {
        let ids: Vec<ObjectId> = self.meta.with(|c| {
            let mut stmt = c.prepare("SELECT object_id FROM objects ORDER BY object_id")?;
            let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(ObjectId(to16(row?)?));
            }
            Ok(v)
        })?;
        let mut report = ReconcileReport::default();
        for id in ids {
            report.checked += 1;
            match self.reconcile_object(id) {
                Ok(r) => {
                    report.copied += r.copied;
                    report.removed += r.removed;
                    report.unsatisfied += usize::from(r.unsatisfied);
                }
                Err(_) => report.failed += 1,
            }
        }
        Ok(report)
    }

    pub(crate) fn reconcile_object(&self, object: ObjectId) -> Result<ObjectReport, DataError> {
        let mut report = ObjectReport::default();
        let info: Option<(Vec<u8>, i64, i64)> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT s.blob_id, o.stored_size, o.checksum FROM objects o
                 JOIN slices s ON s.object_id = o.object_id WHERE o.object_id=?1 LIMIT 1",
                params![object.0.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
        })?;
        // 没有被任何 slice 引用的 object 是垃圾，不参与放置。
        let Some((blob, stored_size, checksum)) = info else {
            return Ok(report);
        };
        let blob = BlobId(to16(blob)?);
        let checksum = checksum as u32;
        let replicas = self.meta.with(|c| super::replica_locations(c, object))?;
        // 持久要求只看持久副本；缓存副本由有效期管理，不算数也不当多余的删。
        let existing: Vec<LocationId> = replicas
            .iter()
            .filter(|r| !r.cache)
            .map(|r| r.loc)
            .collect();
        let policy = self.policy.policy_of(blob);
        let view = self.view();
        let p = plan(&policy, &view, &existing);

        let mut all_added = true;
        for loc in &p.add {
            // 目标位置上已有缓存副本：直接转成持久副本，不用再复制。
            if replicas.iter().any(|r| r.cache && r.loc == *loc) {
                if self.promote_replica(object, *loc)? {
                    report.copied += 1;
                }
                continue;
            }
            match self.copy_replica(object, stored_size as u64, checksum, &replicas, *loc, None) {
                Ok(true) => report.copied += 1,
                Ok(false) => {}
                Err(_) => all_added = false,
            }
        }
        // 只有要求都已用现有副本满足、没有哪份暂时读不到时，才删多余的副本。
        if all_added && p.satisfied() && p.unavailable() == 0 {
            for loc in &p.surplus {
                if self.drop_replica(object, *loc)? {
                    report.removed += 1;
                }
            }
        }
        report.unsatisfied = !p.satisfied();
        if !all_added {
            return Err(DataError::ObjectUnavailable(object));
        }
        Ok(report)
    }

    /// 把缓存副本转成持久副本（去掉有效期）。
    fn promote_replica(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        self.meta.with(|c| {
            Ok(c.execute(
                "UPDATE replicas SET expire_at=NULL WHERE object_id=?1 AND location_id=?2",
                params![object.0.as_slice(), loc.0.as_slice()],
            )? > 0)
        })
    }

    /// 把 object 复制到 `target`，`expire_at` 为 `Some` 时是缓存副本。
    /// 返回 false 表示 object 已不存在，没有复制。
    pub(crate) fn copy_replica(
        &self,
        object: ObjectId,
        stored_size: u64,
        checksum: u32,
        sources: &[super::Replica],
        target: LocationId,
        expire_at: Option<i64>,
    ) -> Result<bool, DataError> {
        let data = self.fetch_replica(object, stored_size, checksum, sources.to_vec())?;
        let store = self.store(target).ok_or(DataError::NoLocation)?;
        let due = ts(self.clock.now().plus(self.options.lease));
        // 登记这次写入。这个位置上已有该 object 的未认领记录（上次失败的写入、或刚被移除
        // 还没回收的副本）时延长它的期限，沿用；已被回收认领的则放弃，等回收完成后再来。
        // 即使认领发生在这之后，提交时撤销登记会失败，复制随之放弃，不会留下记录对不上的副本。
        let registered = self.meta.with(|c| {
            Ok(c.execute(
                "INSERT INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)
                 ON CONFLICT(object_id, location_id) DO UPDATE SET due_at=?3 WHERE claimed=0",
                params![object.0.as_slice(), target.0.as_slice(), due],
            )?)
        })?;
        if registered == 0 {
            return Err(DataError::RegistrationLost);
        }
        match store.put(object, &data) {
            Ok(()) => {}
            // 上一次复制写下了文件但没来得及提交，或者这个位置上留着一份损坏的旧文件。
            // 核对内容：相同就接着提交；不同就放弃，登记到期后由回收删掉，之后再复制。
            Err(crate::storage::StorageError::AlreadyExists) => {
                let same = store
                    .get(object)
                    .map(|d| d.len() as u64 == stored_size && crc32fast::hash(&d) == checksum)
                    .unwrap_or(false);
                if !same {
                    return Err(DataError::Corrupt(object));
                }
            }
            Err(e) => return Err(DataError::Storage(e)),
        }
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let alive: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM objects WHERE object_id=?1",
                    params![object.0.as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            if alive.is_none() {
                // object 已被整理或删除，登记留给回收。
                return Ok(false);
            }
            let n = tx.execute(
                "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND claimed=0",
                params![object.0.as_slice(), target.0.as_slice()],
            )?;
            if n == 0 {
                return Err(DataError::RegistrationLost);
            }
            tx.execute(
                "INSERT OR IGNORE INTO replicas(object_id, location_id, expire_at) VALUES(?1, ?2, ?3)",
                params![object.0.as_slice(), target.0.as_slice(), expire_at],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// 去掉一份副本的记录，物理文件在宽限期后由回收删除（读者可能还在用）。
    fn drop_replica(&self, object: ObjectId, loc: LocationId) -> Result<bool, DataError> {
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let n = tx.execute(
                "DELETE FROM replicas WHERE object_id=?1 AND location_id=?2",
                params![object.0.as_slice(), loc.0.as_slice()],
            )?;
            if n > 0 {
                tx.execute(
                    "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                    params![object.0.as_slice(), loc.0.as_slice(), due],
                )?;
            }
            tx.commit()?;
            Ok(n > 0)
        })
    }
}

#[derive(Default)]
pub(crate) struct ObjectReport {
    pub copied: usize,
    pub removed: usize,
    pub unsatisfied: bool,
}
