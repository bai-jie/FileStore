//! 读缓存、缓存副本的续期和淘汰、只有缓存副本的 object。
//!
//! 缓存副本是带有效期（`expire_at`）的副本。读到没有缓存副本的 object 时排队建缓存，
//! 由后台线程取走执行，不阻塞读；从缓存副本读取会记下时间，批量续期。
//! 过期的缓存副本被淘汰，**唯一的例外**：object 一份持久副本也没有时，缓存副本就是
//! 数据本身，不淘汰。

use std::collections::{HashSet, VecDeque};

use rusqlite::{OptionalExtension, params};

use super::{BlobId, DataError, DataLayer, SliceRow, replica_locations, to16, ts};
use crate::placement::{Policy, WriteAck, plan};
use crate::storage::{LocationId, ObjectId};

const MAX_JOBS: usize = 1024;

#[derive(Default)]
pub(crate) struct Jobs {
    queue: VecDeque<ObjectId>,
    queued: HashSet<ObjectId>,
}

/// 把读缓存要求当作唯一的要求，用来规划缓存副本该在哪里。
pub(crate) fn cache_only(policy: &Policy) -> Option<(Policy, std::time::Duration)> {
    let spec = policy.read_cache.as_ref()?;
    Some((
        Policy {
            durable: vec![spec.requirement.clone()],
            write_ack: WriteAck::All,
            read_cache: None,
            write_cache: None,
        },
        spec.ttl,
    ))
}

pub(crate) struct ObjectInfo {
    pub blob: BlobId,
    pub stored_size: u64,
    pub checksum: u32,
}

impl DataLayer {
    /// 某个 object 所属的 blob 和校验信息；没有被引用则 `None`。
    pub(crate) fn object_info(&self, object: ObjectId) -> Result<Option<ObjectInfo>, DataError> {
        let row: Option<(Vec<u8>, i64, i64)> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT s.blob_id, o.stored_size, o.checksum FROM objects o
                 JOIN slices s ON s.object_id = o.object_id WHERE o.object_id=?1 LIMIT 1",
                params![object.0.as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
        })?;
        row.map(|(b, size, sum)| {
            Ok(ObjectInfo {
                blob: BlobId(to16(b)?),
                stored_size: size as u64,
                checksum: sum as u32,
            })
        })
        .transpose()
    }

    /// 读之后调用：缓存要求的位置上还缺副本的 object 排进队列。
    pub(crate) fn queue_read_cache(&self, blob: BlobId, slices: &[SliceRow]) {
        let policy = self.policy.policy_of(blob);
        let Some((only, _)) = cache_only(&policy) else {
            return;
        };
        let view = self.view();
        let mut jobs = self.cache_jobs.lock().unwrap();
        for s in slices {
            if jobs.queued.contains(&s.object_id) || jobs.queue.len() >= MAX_JOBS {
                continue;
            }
            let existing: Vec<LocationId> = s.locations.iter().map(|r| r.loc).collect();
            if !plan(&only, &view, &existing).add.is_empty() {
                jobs.queued.insert(s.object_id);
                jobs.queue.push_back(s.object_id);
            }
        }
    }

    /// 取走最多 `max` 个排队的任务，建读缓存副本，返回新建的副本数。
    pub fn run_cache_jobs(&self, max: usize) -> usize {
        let mut made = 0;
        for _ in 0..max {
            let Some(object) = ({
                let mut jobs = self.cache_jobs.lock().unwrap();
                let o = jobs.queue.pop_front();
                if let Some(o) = o {
                    jobs.queued.remove(&o);
                }
                o
            }) else {
                break;
            };
            made += self.build_read_cache(object).unwrap_or(0);
        }
        made
    }

    fn build_read_cache(&self, object: ObjectId) -> Result<usize, DataError> {
        let Some(info) = self.object_info(object)? else {
            return Ok(0);
        };
        let policy = self.policy.policy_of(info.blob);
        let Some((only, ttl)) = cache_only(&policy) else {
            return Ok(0);
        };
        let replicas = self.meta.with(|c| replica_locations(c, object))?;
        let existing: Vec<LocationId> = replicas.iter().map(|r| r.loc).collect();
        let p = plan(&only, &self.view(), &existing);
        let expire = Some(ts(self.clock.now().plus(ttl)));
        let mut made = 0;
        for loc in p.add {
            if self
                .copy_replica(
                    object,
                    info.stored_size,
                    info.checksum,
                    &replicas,
                    loc,
                    expire,
                )
                .unwrap_or(false)
            {
                made += 1;
            }
        }
        Ok(made)
    }

    /// 把记下的读取时间写进元数据库续期：剩余有效期不足一半才续，续成“读取时间加有效期”。
    pub fn flush_touches(&self) -> usize {
        let touched: Vec<_> = std::mem::take(&mut *self.touches.lock().unwrap())
            .into_iter()
            .collect();
        let mut renewed = 0;
        for ((object, loc), at) in touched {
            let Ok(Some(info)) = self.object_info(object) else {
                continue;
            };
            let Some((_, ttl)) = cache_only(&self.policy.policy_of(info.blob)) else {
                continue;
            };
            let half = ttl.as_millis() as i64 / 2;
            let new_expire = ts(at.plus(ttl));
            let n = self.meta.with(|c| {
                Ok(c.execute(
                    "UPDATE replicas SET expire_at=?1
                     WHERE object_id=?2 AND location_id=?3 AND expire_at IS NOT NULL AND expire_at < ?4",
                    params![new_expire, object.0.as_slice(), loc.0.as_slice(), ts(at) + half],
                )?)
            });
            renewed += n.unwrap_or(0);
        }
        renewed
    }

    /// 淘汰已过期的缓存副本，但 object 没有任何持久副本（连离线位置上的也没有）时不动。
    /// 物理文件经宽限期后由回收删除。返回淘汰的个数。
    pub fn evict_expired(&self) -> Result<usize, DataError> {
        let now = ts(self.clock.now());
        let due = ts(self.clock.now().plus(self.options.gc_grace));
        let victims: Vec<(ObjectId, LocationId)> = self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT r.object_id, r.location_id FROM replicas r
                 WHERE r.expire_at IS NOT NULL AND r.expire_at <= ?1
                   AND EXISTS (SELECT 1 FROM replicas d WHERE d.object_id = r.object_id AND d.expire_at IS NULL)",
            )?;
            let rows = stmt.query_map(params![now], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            let mut v = Vec::new();
            for row in rows {
                let (o, l) = row?;
                v.push((ObjectId(to16(o)?), LocationId(to16(l)?)));
            }
            Ok(v)
        })?;
        let mut evicted = 0;
        for (object, loc) in victims {
            // 删除时再确认一次：仍然过期、仍然有持久副本。
            let n = self.meta.with(|c| {
                let tx = c.transaction()?;
                let n = tx.execute(
                    "DELETE FROM replicas WHERE object_id=?1 AND location_id=?2
                       AND expire_at IS NOT NULL AND expire_at <= ?3
                       AND EXISTS (SELECT 1 FROM replicas d WHERE d.object_id=?1 AND d.expire_at IS NULL)",
                    params![object.0.as_slice(), loc.0.as_slice(), now],
                )?;
                if n > 0 {
                    tx.execute(
                        "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                        params![object.0.as_slice(), loc.0.as_slice(), due],
                    )?;
                }
                tx.commit()?;
                Ok(n)
            })?;
            evicted += n;
        }
        Ok(evicted)
    }

    /// 只有缓存副本（没有任何持久副本）的 object 及其大小：这些数据还没落到持久位置。
    pub fn cache_only_objects(&self) -> Result<Vec<(ObjectId, u64)>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT o.object_id, o.stored_size FROM objects o
                 WHERE EXISTS (SELECT 1 FROM replicas r WHERE r.object_id = o.object_id)
                   AND NOT EXISTS (SELECT 1 FROM replicas d WHERE d.object_id = o.object_id AND d.expire_at IS NULL)
                 ORDER BY o.object_id",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
            let mut v = Vec::new();
            for row in rows {
                let (o, size) = row?;
                v.push((ObjectId(to16(o)?), size as u64));
            }
            Ok(v)
        })
    }
}
