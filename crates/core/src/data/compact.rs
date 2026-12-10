//! 整理（compaction）：把一个 tile 里碎片化、相互遮蔽的 slice 合并成互不重叠的完整 object。
//!
//! 乐观提交：先读 tile 的 slice 和版本，写好新 object，再在事务里检查版本没变才切换；
//! 版本变了（期间有写入或截断）就放弃，新 object 由待删除表里的登记回收。

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use rusqlite::{OptionalExtension, params};

use super::resolve::resolve;
use super::{
    BlobId, DataError, DataLayer, SliceRow, release_unreferenced, require_blob, tile_rows, ts,
};
use crate::storage::ObjectId;

/// 一次整理的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactOutcome {
    /// 已经整理，旧 object 进入待删除表。
    Compacted,
    /// 不需要整理（没达到触发条件，或整理之后也不会更好）。
    NotNeeded,
    /// 这个 tile 没有 slice。
    Empty,
    /// 整理期间这个 tile 被改动，放弃了这次整理。
    Conflict,
}

impl DataLayer {
    /// 整理一个 tile。`force` 为真时不看触发条件，只要整理之后会更好就整理。
    pub fn compact_tile(
        &self,
        id: BlobId,
        tile: u64,
        force: bool,
    ) -> Result<CompactOutcome, DataError> {
        let tile_size = self.tile_size;
        let (start, end) = (tile * tile_size, (tile + 1) * tile_size);

        // 1. 读 tile 当前的 slice 和版本。
        let snapshot = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let version: Option<i64> = tx
                .query_row(
                    "SELECT version FROM tile_state WHERE blob_id=?1 AND tile_idx=?2",
                    params![id.0.as_slice(), tile as i64],
                    |r| r.get(0),
                )
                .optional()?;
            Ok((version, tile_rows(&tx, id, tile)?))
        })?;
        let (version, rows) = snapshot;
        let Some(version) = version else {
            return Ok(CompactOutcome::Empty);
        };
        if rows.is_empty() {
            return Ok(CompactOutcome::Empty);
        }

        // 2. 算出整理之后的样子：可见部分合并成连续的段，空洞保持为空洞。
        let spans: Vec<_> = rows.iter().map(SliceRow::span).collect();
        let all_segments = resolve(&spans, start, end);
        // 已经完整可见、又足够大的 slice 原样保留，不重写：只整理它们之间零碎和被遮住的部分，
        // 否则在一个大 tile 里反复写小块，每次都要把整个 tile 重写一遍。
        let mut visible_parts = vec![0usize; rows.len()];
        for seg in &all_segments {
            visible_parts[seg.slice] += 1;
        }
        let keep: Vec<bool> = rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                visible_parts[i] == 1
                    && r.object_offset == 0
                    && r.length >= self.options.max_object_size / 2
                    && all_segments
                        .iter()
                        .any(|g| g.slice == i && g.len == r.length)
            })
            .collect();
        let segments: Vec<_> = all_segments
            .iter()
            .copied()
            .filter(|g| !keep[g.slice])
            .collect();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for seg in &segments {
            match runs.last_mut() {
                Some((s, len)) if *s + *len == seg.start => *len += seg.len,
                _ => runs.push((seg.start, seg.len)),
            }
        }
        let visible: u64 = runs.iter().map(|(_, l)| *l).sum();
        let total: u64 = rows
            .iter()
            .zip(&keep)
            .filter(|(_, k)| !**k)
            .map(|(r, _)| r.length)
            .sum();
        let garbage = total - visible;
        let work_rows = keep.iter().filter(|k| !**k).count();
        let new_count: u64 = runs
            .iter()
            .map(|(_, l)| l.div_ceil(self.options.max_object_size))
            .sum();

        // slice 多要整理后能少掉不少才算触发条件（至少阈值的一半）：许多互不相连的
        // 小段，整理之后还是同样多的段，反复整理只是白白重写。
        let gain = (work_rows as u64).saturating_sub(new_count);
        let triggered = (rows.len() >= self.options.compact_slice_threshold
            && gain >= (self.options.compact_slice_threshold as u64 / 2).max(1))
            || (total > 0 && garbage as f64 / total as f64 >= self.options.compact_garbage_ratio);
        if !force && !triggered {
            return Ok(CompactOutcome::NotNeeded);
        }
        if work_rows == 0 || (garbage == 0 && work_rows as u64 <= new_count) {
            return Ok(CompactOutcome::NotNeeded);
        }

        // 3. 读出可见数据，写成新 object。
        let mut fetched: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        let mut new_data: Vec<(u64, Vec<u8>)> = Vec::new();
        for (run_start, run_len) in &runs {
            let mut buf = vec![0u8; *run_len as usize];
            for seg in segments
                .iter()
                .filter(|s| s.start >= *run_start && s.start < run_start + run_len)
            {
                let row = &rows[seg.slice];
                let data = match fetched.entry(row.object_id) {
                    Entry::Occupied(e) => e.into_mut(),
                    Entry::Vacant(e) => e.insert(self.fetch_object(row)?),
                };
                let from = seg.object_offset as usize;
                let dst = (seg.start - run_start) as usize;
                buf[dst..dst + seg.len as usize]
                    .copy_from_slice(&data[from..from + seg.len as usize]);
            }
            new_data.push((*run_start, buf));
        }
        let mut uploaded = Vec::new();
        for (run_start, buf) in &new_data {
            for (chunk_start, chunk) in self.split(*run_start, buf) {
                uploaded.push(self.upload(id, chunk_start, chunk)?);
            }
        }

        #[cfg(test)]
        {
            // 先取出再调用，不能在持有锁的时候执行挂钩（挂钩里的刷出会再次进入这里）。
            let hook = self.after_compact_upload.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(self);
            }
        }

        // 4. 提交：版本没变才切换。
        let old_objects: Vec<ObjectId> = {
            let mut v: Vec<_> = rows
                .iter()
                .zip(&keep)
                .filter(|(_, k)| !**k)
                .map(|(r, _)| r.object_id)
                .collect();
            v.sort();
            v.dedup();
            v
        };
        let grace_due = ts(self.clock.now().plus(self.options.gc_grace));
        self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let current: Option<i64> = tx
                .query_row(
                    "SELECT version FROM tile_state WHERE blob_id=?1 AND tile_idx=?2",
                    params![id.0.as_slice(), tile as i64],
                    |r| r.get(0),
                )
                .optional()?;
            if current != Some(version) {
                return Ok(CompactOutcome::Conflict);
            }
            for u in &uploaded {
                super::commit_object(&tx, u)?;
            }
            for (r, k) in rows.iter().zip(&keep) {
                if !*k {
                    tx.execute(
                        "DELETE FROM slices WHERE blob_id=?1 AND tile_idx=?2 AND seq=?3",
                        params![id.0.as_slice(), tile as i64, r.seq as i64],
                    )?;
                }
            }
            // 新 slice 的序号接在保留的 slice 之后；它们互不重叠，也不与保留的重叠。
            let base = rows
                .iter()
                .zip(&keep)
                .filter(|(_, k)| **k)
                .map(|(r, _)| r.seq as i64)
                .max()
                .unwrap_or(0);
            for (i, u) in uploaded.iter().enumerate() {
                tx.execute(
                    "INSERT INTO slices(blob_id, tile_idx, blob_offset, length, object_id, object_offset, seq)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
                    params![
                        id.0.as_slice(),
                        tile as i64,
                        u.blob_offset as i64,
                        u.len as i64,
                        u.object_id.0.as_slice(),
                        base + i as i64 + 1
                    ],
                )?;
            }
            // 整理不是用户的写入，不更新最后写入时间。
            tx.execute(
                "UPDATE tile_state SET version = version + 1 WHERE blob_id=?1 AND tile_idx=?2",
                params![id.0.as_slice(), tile as i64],
            )?;
            release_unreferenced(&tx, &old_objects, grace_due)?;
            tx.commit()?;
            Ok(CompactOutcome::Compacted)
        })
    }

    /// 整理一个 blob 里所有 slice 的 tile，返回实际整理了几个。
    pub fn compact_blob(&self, id: BlobId, force: bool) -> Result<usize, DataError> {
        let tiles: Vec<u64> = self.meta.with(|c| {
            require_blob(&c.transaction()?, id)?;
            let mut stmt = c.prepare(
                "SELECT DISTINCT tile_idx FROM slices WHERE blob_id=?1 ORDER BY tile_idx",
            )?;
            let rows = stmt.query_map(params![id.0.as_slice()], |r| r.get::<_, i64>(0))?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row? as u64);
            }
            Ok(v)
        })?;
        let mut done = 0;
        for tile in tiles {
            if self.compact_tile(id, tile, force)? == CompactOutcome::Compacted {
                done += 1;
            }
        }
        Ok(done)
    }
}
