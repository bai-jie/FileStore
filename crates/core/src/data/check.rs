//! 检查：逐个副本读出来核对大小和校验和，找出丢失和损坏的副本；可选修复。
//!
//! 修复只移除有问题的副本记录（物理文件交给待删除表），并且只在该 object 另有一份
//! 本次核对通过的副本时才这么做；之后调和器会从好的副本补回来。
//! 没有任何好副本的 object 报告为丢失，不改动任何记录。
//! 接入不上的位置上的副本无法核对，只计数。

use std::collections::BTreeMap;

use rusqlite::params;

use super::{DataError, DataLayer, to16, ts};
use crate::storage::{LocationId, ObjectId, StorageError};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// 核对了几份副本。
    pub checked: usize,
    /// 文件不存在的副本。
    pub missing: Vec<(ObjectId, LocationId)>,
    /// 大小或校验和不符的副本。
    pub corrupt: Vec<(ObjectId, LocationId)>,
    /// 位置接入不上、没能核对的副本数。
    pub unreachable: usize,
    /// 没有任何好副本、也没有因接入不上而无法核对的副本的 object：数据已经丢失。
    pub lost: Vec<ObjectId>,
    /// 修复时移除的副本记录数。
    pub repaired: usize,
}

impl DataLayer {
    pub fn check(&self, repair: bool) -> Result<CheckReport, DataError> {
        let rows: Vec<(ObjectId, LocationId, u64, u32)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, r.location_id, o.stored_size, o.checksum
                 FROM replicas r JOIN objects o ON o.object_id = r.object_id
                 ORDER BY r.object_id, r.location_id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l, size, sum) = row?;
                v.push((
                    ObjectId(to16(o)?),
                    LocationId(to16(l)?),
                    size as u64,
                    sum as u32,
                ));
            }
            Ok(v)
        })?;
        let mut report = CheckReport::default();
        // 每个 object：好副本数、接入不上的副本数。
        let mut tally: BTreeMap<ObjectId, (usize, usize)> = BTreeMap::new();
        for (object, loc, size, sum) in rows {
            let entry = tally.entry(object).or_default();
            let Some(store) = self.store(loc) else {
                report.unreachable += 1;
                entry.1 += 1;
                continue;
            };
            report.checked += 1;
            match store.get(object) {
                Ok(data) if data.len() as u64 == size && crc32fast::hash(&data) == sum => {
                    entry.0 += 1;
                }
                Ok(_) => report.corrupt.push((object, loc)),
                Err(StorageError::NotFound) => report.missing.push((object, loc)),
                // 暂时读不出来（离线、超时等）：不下结论。
                Err(_) => {
                    report.unreachable += 1;
                    entry.1 += 1;
                }
            }
        }
        for (object, (good, unknown)) in &tally {
            if *good == 0 && *unknown == 0 {
                report.lost.push(*object);
            }
        }
        if repair {
            let due = ts(self.clock.now().plus(self.options.gc_grace));
            let bad: Vec<(ObjectId, LocationId)> = report
                .missing
                .iter()
                .chain(report.corrupt.iter())
                .filter(|(o, _)| tally[o].0 > 0)
                .copied()
                .collect();
            for (object, loc) in bad {
                let removed = self.meta.with(|c| {
                    let tx = c.transaction()?;
                    let n = tx.execute(
                        "DELETE FROM replicas WHERE object_id=?1 AND location_id=?2",
                        params![object.0.as_slice(), loc.0.as_slice()],
                    )?;
                    if n > 0 {
                        tx.execute(
                            "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed)
                             VALUES(?1, ?2, ?3, 0)",
                            params![object.0.as_slice(), loc.0.as_slice(), due],
                        )?;
                    }
                    tx.commit()?;
                    Ok(n)
                })?;
                report.repaired += removed;
            }
        }
        Ok(report)
    }
}
