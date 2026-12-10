//! 数据层的参照模型：每个 blob 就是一个字节数组。
//!
//! 随机生成 创建、写、读、截断、刷出、删除、重启、回收 等操作，同时作用于真实的数据层和参照模型，
//! 比较每一步的结果。参照模型区分“当前”（含未刷出的写入）和“持久”（上次刷出或截断后的内容），
//! 重启后当前内容回到持久内容。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;

use crate::clock::{ManualClock, Timestamp};
use crate::data::{BlobId, CompactOutcome, DataError, DataLayer, Options};
use crate::meta::Meta;
use crate::storage::memory::{Control, MemoryStore, Op};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};

pub const TILE_SIZE: u64 = 16;
pub const MAX_OBJECT_SIZE: u64 = 6;

#[derive(Clone, Debug)]
pub enum Action {
    Create,
    Write {
        blob: usize,
        offset: u64,
        data: Vec<u8>,
    },
    Read {
        blob: usize,
        offset: u64,
        len: u64,
    },
    Truncate {
        blob: usize,
        len: u64,
    },
    Length {
        blob: usize,
    },
    Flush {
        blob: usize,
    },
    /// 让下一次 `Put` 失败再刷出：刷出必须失败，且不能改变任何可见内容。
    FlushFailing {
        blob: usize,
    },
    Delete {
        blob: usize,
    },
    /// 对一个已经删除的 blob 调用各种方法，都必须返回“不存在”。
    UseDeleted {
        pick: usize,
    },
    /// 整理这个 blob 的所有 tile（不看触发条件）；内容必须不变，tile 里不再有被遮蔽的 slice。
    Compact {
        blob: usize,
    },
    /// 丢掉所有内存状态重新打开，未刷出的写入丢失。
    Restart,
    /// 让时间走过租约和宽限期，再回收。
    Reclaim,
}

pub fn actions_strategy() -> impl Strategy<Value = Vec<Action>> {
    let blob = 0usize..4;
    let action = prop_oneof![
        2 => Just(Action::Create),
        8 => (blob.clone(), 0u64..60, prop::collection::vec(any::<u8>(), 1..20))
            .prop_map(|(blob, offset, data)| Action::Write { blob, offset, data }),
        6 => (blob.clone(), 0u64..70, 0u64..40)
            .prop_map(|(blob, offset, len)| Action::Read { blob, offset, len }),
        3 => (blob.clone(), 0u64..70).prop_map(|(blob, len)| Action::Truncate { blob, len }),
        2 => blob.clone().prop_map(|blob| Action::Length { blob }),
        4 => blob.clone().prop_map(|blob| Action::Flush { blob }),
        1 => blob.clone().prop_map(|blob| Action::FlushFailing { blob }),
        1 => blob.clone().prop_map(|blob| Action::Delete { blob }),
        1 => (0usize..8).prop_map(|pick| Action::UseDeleted { pick }),
        2 => blob.clone().prop_map(|blob| Action::Compact { blob }),
        2 => Just(Action::Restart),
        2 => Just(Action::Reclaim),
    ];
    prop::collection::vec(action, 0..80)
}

struct ModelBlob {
    id: BlobId,
    current: Vec<u8>,
    durable: Vec<u8>,
}

pub struct Env {
    meta: Arc<Meta>,
    store: Arc<MemoryStore>,
    control: Control,
    clock: ManualClock,
    compact_threshold: usize,
    pub layer: DataLayer,
}

impl Env {
    pub fn new() -> Self {
        Self::with_compact_threshold(3)
    }

    /// 刷出之后 tile 里的 slice 数达到 `threshold` 就自动整理。
    pub fn with_compact_threshold(threshold: usize) -> Self {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init_tile_size(TILE_SIZE).unwrap();
        let (store, control) = MemoryStore::standalone(None);
        let store = Arc::new(store);
        let clock = ManualClock::new(Timestamp(1_000_000));
        let layer = Self::layer(&meta, &store, &clock, threshold);
        Env {
            meta,
            store,
            control,
            clock,
            compact_threshold: threshold,
            layer,
        }
    }

    fn layer(
        meta: &Arc<Meta>,
        store: &Arc<MemoryStore>,
        clock: &ManualClock,
        threshold: usize,
    ) -> DataLayer {
        let stores: Vec<(LocationId, Arc<dyn ObjectStore>)> =
            vec![(LocationId([1; 16]), store.clone() as Arc<dyn ObjectStore>)];
        let options = Options {
            max_object_size: MAX_OBJECT_SIZE,
            // 很低的触发条件，让随机测试里也会自动整理。
            compact_slice_threshold: threshold,
            // 阈值取最大值表示关闭自动整理：占比条件也一并关掉。
            compact_garbage_ratio: if threshold == usize::MAX { 2.0 } else { 0.5 },
            // 模型假定没刷出的写入留在缓冲里，所以关掉自动刷出。
            max_dirty_per_blob: u64::MAX,
            max_dirty_total: u64::MAX,
            ..Options::default()
        };
        DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options).unwrap()
    }

    pub fn restart(&mut self) {
        self.layer = Self::layer(&self.meta, &self.store, &self.clock, self.compact_threshold);
    }

    pub fn control(&self) -> &Control {
        &self.control
    }

    /// 时间走过租约和宽限期后回收。
    pub fn reclaim_everything(&self) -> usize {
        self.clock.advance(Duration::from_secs(3600));
        self.layer.reclaim().unwrap()
    }

    /// 独立算一遍每个 tile 里 slice 的总长度和可见字节数，以及每个 object 的可见字节数。
    /// 用最朴素的做法：按序号从小到大把 slice 涂到逐字节的数组上。
    pub fn visible_accounting(&self) -> Result<VisibleAccounting, String> {
        type Row = (Vec<u8>, i64, i64, i64, Vec<u8>, i64);
        let (rows, recorded): (Vec<Row>, Vec<(Vec<u8>, i64)>) = self
            .meta
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT blob_id, tile_idx, blob_offset, length, object_id, seq FROM slices ORDER BY blob_id, tile_idx, seq",
                )?;
                let rows: Vec<Row> = stmt
                    .query_map([], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                    })?
                    .collect::<Result<_, _>>()?;
                let mut stmt = c.prepare("SELECT object_id, live_bytes FROM objects")?;
                let recorded: Vec<(Vec<u8>, i64)> = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                Ok((rows, recorded))
            })
            .map_err(|e| e.to_string())?;
        type Painted = (u64, Vec<Option<Vec<u8>>>);
        let mut tiles: std::collections::BTreeMap<(Vec<u8>, i64), Painted> = Default::default();
        for (blob, tile, off, len, oid, _seq) in rows {
            let entry = tiles.entry((blob, tile)).or_insert((0, vec![None; 256]));
            entry.0 += len as u64;
            for p in off..off + len {
                entry.1[p as usize] = Some(oid.clone());
            }
        }
        let mut per_tile = Vec::new();
        let mut per_object: std::collections::HashMap<Vec<u8>, i64> = Default::default();
        for ((blob, tile), (total, painted)) in tiles {
            let mut visible = 0u64;
            for oid in painted.into_iter().flatten() {
                visible += 1;
                *per_object.entry(oid).or_default() += 1;
            }
            per_tile.push((blob, tile, total, visible));
        }
        for (oid, live) in recorded {
            let expected = per_object.get(&oid).copied().unwrap_or(0);
            if live != expected {
                return Err(format!(
                    "object 的 live_bytes 是 {live}，实际可见 {expected}"
                ));
            }
        }
        Ok(VisibleAccounting { per_tile })
    }

    /// 回收之后：存储位置里的 object 恰好等于元数据里记录的 object，待删除表为空。
    pub fn check_no_leaks(&self) -> Result<(), String> {
        let (recorded, replicas, queued): (HashSet<ObjectId>, HashSet<ObjectId>, i64) = self
            .meta
            .with(|c| {
                let ids = |sql: &str| -> Result<HashSet<ObjectId>, DataError> {
                    let mut stmt = c.prepare(sql)?;
                    let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
                    let mut set = HashSet::new();
                    for row in rows {
                        let v: [u8; 16] = row?.try_into().unwrap();
                        set.insert(ObjectId(v));
                    }
                    Ok(set)
                };
                let objects = ids("SELECT object_id FROM objects")?;
                let replicas = ids("SELECT object_id FROM replicas")?;
                let queued: i64 = c.query_row("SELECT COUNT(*) FROM gc_queue", [], |r| r.get(0))?;
                Ok((objects, replicas, queued))
            })
            .map_err(|e| e.to_string())?;
        let stored: HashSet<ObjectId> = self.control.object_ids().into_iter().collect();
        if recorded != stored {
            return Err(format!(
                "存储位置里的 object 与元数据不一致：元数据 {} 个，存储 {} 个，多出 {:?}，缺少 {:?}",
                recorded.len(),
                stored.len(),
                stored.difference(&recorded).collect::<Vec<_>>(),
                recorded.difference(&stored).collect::<Vec<_>>(),
            ));
        }
        if recorded != replicas {
            return Err("objects 与 replicas 不一致".into());
        }
        let unreferenced: i64 = self
            .meta
            .with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM objects WHERE object_id NOT IN (SELECT object_id FROM slices)",
                    [],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        if unreferenced != 0 {
            return Err(format!(
                "有 {unreferenced} 个 object 没有被任何 slice 引用，却没有进入待删除表"
            ));
        }
        if queued != 0 {
            return Err(format!("回收之后待删除表还有 {queued} 条"));
        }
        Ok(())
    }
}

/// 每个 tile 的（blob、tile 编号、slice 总长度、可见字节数）。
pub struct VisibleAccounting {
    pub per_tile: Vec<(Vec<u8>, i64, u64, u64)>,
}

fn set_len(v: &mut Vec<u8>, len: usize) {
    v.resize(len, 0);
}

fn check<T: PartialEq + std::fmt::Debug>(
    step: usize,
    what: &str,
    actual: T,
    expected: T,
) -> Result<(), String> {
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "第 {step} 步 {what}：实际 {actual:?}，参照模型 {expected:?}"
        ))
    }
}

pub fn run_actions(actions: &[Action]) -> Result<(), String> {
    let mut env = Env::new();
    let mut live: Vec<ModelBlob> = Vec::new();
    let mut deleted: Vec<BlobId> = Vec::new();

    for (step, action) in actions.iter().enumerate() {
        env.visible_accounting()
            .map_err(|e| format!("第 {step} 步之前：{e}"))?;
        match action {
            Action::Create => {
                let id = env
                    .layer
                    .create()
                    .map_err(|e| format!("第 {step} 步 create：{e}"))?;
                live.push(ModelBlob {
                    id,
                    current: vec![],
                    durable: vec![],
                });
            }
            Action::UseDeleted { pick } => {
                if deleted.is_empty() {
                    continue;
                }
                let id = deleted[pick % deleted.len()];
                let nf = Err(DataError::BlobNotFound);
                check(step, "已删除 blob 的 length", env.layer.length(id), nf)?;
                let nf = Err(DataError::BlobNotFound);
                check(step, "已删除 blob 的 read", env.layer.read_at(id, 0, 4), nf)?;
                let nf = Err(DataError::BlobNotFound);
                check(
                    step,
                    "已删除 blob 的 write",
                    env.layer.write_at(id, 0, b"x"),
                    nf,
                )?;
                let nf = Err(DataError::BlobNotFound);
                check(
                    step,
                    "已删除 blob 的 truncate",
                    env.layer.truncate(id, 0),
                    nf,
                )?;
                let nf = Err(DataError::BlobNotFound);
                check(step, "已删除 blob 的 flush", env.layer.flush(id), nf)?;
                let nf = Err(DataError::BlobNotFound);
                check(step, "已删除 blob 的 delete", env.layer.delete(id), nf)?;
            }
            Action::Restart => {
                env.restart();
                for b in &mut live {
                    b.current = b.durable.clone();
                }
            }
            Action::Reclaim => {
                env.reclaim_everything();
                env.check_no_leaks()
                    .map_err(|e| format!("第 {step} 步 回收后：{e}"))?;
            }
            Action::Write { blob, .. }
            | Action::Read { blob, .. }
            | Action::Truncate { blob, .. }
            | Action::Length { blob }
            | Action::Flush { blob }
            | Action::Compact { blob }
            | Action::FlushFailing { blob }
            | Action::Delete { blob } => {
                if live.is_empty() {
                    continue;
                }
                let idx = blob % live.len();
                let b = &mut live[idx];
                match action {
                    Action::Write { offset, data, .. } => {
                        env.layer
                            .write_at(b.id, *offset, data)
                            .map_err(|e| format!("第 {step} 步 write：{e}"))?;
                        let end = *offset as usize + data.len();
                        if b.current.len() < end {
                            set_len(&mut b.current, end);
                        }
                        b.current[*offset as usize..end].copy_from_slice(data);
                    }
                    Action::Read { offset, len, .. } => {
                        let actual = env.layer.read_at(b.id, *offset, *len);
                        let start = (*offset as usize).min(b.current.len());
                        let stop = (offset.saturating_add(*len) as usize).min(b.current.len());
                        let expected = Ok(b.current[start..stop].to_vec());
                        check(step, &format!("read({offset}, {len})"), actual, expected)?;
                    }
                    Action::Truncate { len, .. } => {
                        env.layer
                            .truncate(b.id, *len)
                            .map_err(|e| format!("第 {step} 步 truncate：{e}"))?;
                        set_len(&mut b.current, *len as usize);
                        set_len(&mut b.durable, *len as usize);
                    }
                    Action::Length { .. } => {
                        check(
                            step,
                            "length",
                            env.layer.length(b.id),
                            Ok(b.current.len() as u64),
                        )?;
                    }
                    Action::Flush { .. } => {
                        env.layer
                            .flush(b.id)
                            .map_err(|e| format!("第 {step} 步 flush：{e}"))?;
                        b.durable = b.current.clone();
                    }
                    Action::Compact { .. } => {
                        env.layer
                            .compact_blob(b.id, true)
                            .map_err(|e| format!("第 {step} 步 compact：{e}"))?;
                        // 整理不改变内容。
                        check(
                            step,
                            "整理之后的内容",
                            env.layer.read_at(b.id, 0, 1000),
                            Ok(b.current.clone()),
                        )?;
                        // 整理之后这个 blob 的每个 tile 里都没有被遮蔽的部分。
                        let acct = env
                            .visible_accounting()
                            .map_err(|e| format!("第 {step} 步：{e}"))?;
                        for (blob, tile, total, visible) in acct.per_tile {
                            if blob == b.id.0 && total != visible {
                                return Err(format!(
                                    "第 {step} 步 整理之后 tile {tile} 里还有 {} 字节被遮蔽",
                                    total - visible
                                ));
                            }
                        }
                    }
                    Action::FlushFailing { .. } => {
                        env.control()
                            .fail_next(Op::Put, StorageError::Transient("注入".into()), 1);
                        match env.layer.flush(b.id) {
                            Err(DataError::Storage(StorageError::Transient(_))) => {}
                            Ok(()) => {
                                // 缓冲是空的，没有发生 Put，所以此时当前内容必须等于持久内容。
                                check(step, "空缓冲时刷出", &b.current, &b.durable)?;
                            }
                            Err(e) => {
                                return Err(format!("第 {step} 步 注入失败的 flush：意外的 {e}"));
                            }
                        }
                        env.control().clear_failures();
                    }
                    Action::Delete { .. } => {
                        env.layer
                            .delete(b.id)
                            .map_err(|e| format!("第 {step} 步 delete：{e}"))?;
                        deleted.push(b.id);
                        live.remove(idx);
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    env.visible_accounting()
        .map_err(|e| format!("收尾前：{e}"))?;
    // 收尾：重启一次，核对每个 blob 的完整内容、长度，再回收并检查不泄漏。
    env.restart();
    for b in &mut live {
        b.current = b.durable.clone();
        check(
            actions.len(),
            "收尾时的长度",
            env.layer.length(b.id),
            Ok(b.current.len() as u64),
        )?;
        check(
            actions.len(),
            "收尾时的完整内容",
            env.layer.read_at(b.id, 0, 1000),
            Ok(b.current.clone()),
        )?;
    }
    let mut ids: Vec<_> = live.iter().map(|b| b.id).collect();
    ids.sort();
    check(actions.len(), "list", env.layer.list(), Ok(ids))?;
    env.reclaim_everything();
    env.check_no_leaks().map_err(|e| format!("收尾回收后：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(300))]
        #[test]
        fn data_layer_matches_the_reference_model(actions in actions_strategy()) {
            run_actions(&actions).map_err(proptest::test_runner::TestCaseError::fail)?;
        }
    }

    #[test]
    fn write_flush_read_round_trip_across_tiles_and_objects() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        let data: Vec<u8> = (0..50).collect();
        env.layer.write_at(id, 3, &data).unwrap();
        env.layer.flush(id).unwrap();
        assert_eq!(env.layer.length(id).unwrap(), 53);
        assert_eq!(env.layer.read_at(id, 3, 50).unwrap(), data);
        // 起点之前是稀疏零。
        assert_eq!(env.layer.read_at(id, 0, 3).unwrap(), vec![0, 0, 0]);
        // 50 字节横跨多个 tile，并按 6 字节一个 object 切分，一个 object 不会跨 tile。
        assert!(env.control().object_count() >= 9);
    }

    #[test]
    fn unflushed_writes_are_visible_but_not_durable() {
        let mut env = Env::new();
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, b"hello").unwrap();
        assert_eq!(env.layer.read_at(id, 0, 5).unwrap(), b"hello");
        env.restart();
        assert_eq!(env.layer.length(id).unwrap(), 0);
    }

    #[test]
    fn overwrite_shows_the_newest_data() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, b"aaaaaaaa").unwrap();
        env.layer.flush(id).unwrap();
        env.layer.write_at(id, 2, b"XY").unwrap();
        env.layer.flush(id).unwrap();
        assert_eq!(env.layer.read_at(id, 0, 8).unwrap(), b"aaXYaaaa");
    }

    #[test]
    fn delete_and_truncate_leave_no_garbage_after_reclaim() {
        let env = Env::new();
        let a = env.layer.create().unwrap();
        env.layer.write_at(a, 0, &[1; 40]).unwrap();
        env.layer.flush(a).unwrap();
        env.layer.truncate(a, 5).unwrap();
        env.layer.delete(a).unwrap();
        assert!(env.control().object_count() > 0);
        // 宽限期之内不回收。
        assert_eq!(env.layer.reclaim().unwrap(), 0);
        assert!(env.reclaim_everything() > 0);
        assert_eq!(env.control().object_count(), 0);
        env.check_no_leaks().unwrap();
    }

    #[test]
    fn compaction_gives_way_to_a_write_that_lands_meanwhile() {
        let env = Env::with_compact_threshold(usize::MAX);
        let id = env.layer.create().unwrap();
        // 三次写入造成重叠的 slice，值得整理。
        for (off, byte) in [(0u64, 1u8), (2, 2), (4, 3)] {
            env.layer.write_at(id, off, &[byte; 6]).unwrap();
            env.layer.flush(id).unwrap();
        }
        let expected_before = env.layer.read_at(id, 0, 20).unwrap();
        // 整理写完新 object、提交之前，另一个写入刷出并提交了。
        *env.layer.after_compact_upload.lock().unwrap() = Some(Box::new(move |layer| {
            layer.write_at(id, 1, &[9, 9]).unwrap();
            layer.flush(id).unwrap();
        }));
        assert_eq!(
            env.layer.compact_tile(id, 0, true),
            Ok(CompactOutcome::Conflict)
        );
        // 新的写入没有被整理冲掉。
        let mut expected = expected_before;
        expected[1] = 9;
        expected[2] = 9;
        assert_eq!(env.layer.read_at(id, 0, 20).unwrap(), expected);
        // 放弃的整理留下的 object 由登记回收，不泄漏。
        env.reclaim_everything();
        env.check_no_leaks().unwrap();
        // 之后再整理就成功，内容不变。
        assert_eq!(
            env.layer.compact_tile(id, 0, true),
            Ok(CompactOutcome::Compacted)
        );
        assert_eq!(env.layer.read_at(id, 0, 20).unwrap(), expected);
    }

    #[test]
    fn compaction_keeps_holes_and_removes_shadowed_bytes() {
        let env = Env::with_compact_threshold(usize::MAX);
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, &[1; 4]).unwrap();
        env.layer.flush(id).unwrap();
        env.layer.write_at(id, 10, &[2; 4]).unwrap();
        env.layer.flush(id).unwrap();
        env.layer.write_at(id, 0, &[3; 4]).unwrap();
        env.layer.flush(id).unwrap();
        let before = env.layer.read_at(id, 0, 14).unwrap();
        assert_eq!(
            env.layer.compact_tile(id, 0, true),
            Ok(CompactOutcome::Compacted)
        );
        assert_eq!(env.layer.read_at(id, 0, 14).unwrap(), before);
        // 两段可见数据，中间的空洞没有被填成数据：两个 object。
        env.reclaim_everything();
        assert_eq!(env.control().object_count(), 2);
        // 已经整理好的 tile 不会反复整理。
        assert_eq!(
            env.layer.compact_tile(id, 0, true),
            Ok(CompactOutcome::NotNeeded)
        );
    }

    #[test]
    fn automatic_compaction_follows_the_thresholds() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        for i in 0..6u8 {
            env.layer.write_at(id, 0, &[i; 4]).unwrap();
            env.layer.flush(id).unwrap();
        }
        // 阈值是 3：刷出之后会自动整理，tile 里不会堆到 6 个 slice。
        let slices: i64 = env
            .meta
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM slices", [], |r| r.get(0))?))
            .unwrap();
        assert!(slices <= 3, "slice 数 {slices}");
        assert_eq!(env.layer.read_at(id, 0, 4).unwrap(), vec![5; 4]);
    }

    #[test]
    fn compaction_leaves_large_clean_slices_alone() {
        let env = Env::with_compact_threshold(usize::MAX);
        let id = env.layer.create().unwrap();
        // tile 0（16 字节）：写满，被切成 6、6、4 字节的 object。
        env.layer.write_at(id, 0, &[1; 16]).unwrap();
        env.layer.flush(id).unwrap();
        let big_before = env.control.object_ids();
        // 在第一个 object 的中间改 1 字节，再在尾部改 1 字节。
        env.layer.write_at(id, 2, &[9; 1]).unwrap();
        env.layer.flush(id).unwrap();
        env.layer.write_at(id, 14, &[8; 1]).unwrap();
        env.layer.flush(id).unwrap();
        assert_eq!(env.layer.compact_blob(id, true).unwrap(), 1);
        let mut expect = vec![1u8; 16];
        expect[2] = 9;
        expect[14] = 8;
        assert_eq!(env.layer.read_at(id, 0, 16).unwrap(), expect);
        // 中间那个 6 字节的 object（6..12）完整可见，整理后仍被 slice 引用，没有被重写。
        let still: usize = big_before
            .iter()
            .filter(|o| {
                env.meta
                    .with(|c| {
                        Ok(c.query_row(
                            "SELECT COUNT(*) FROM slices WHERE object_id=?1",
                            rusqlite::params![o.0.as_slice()],
                            |r| r.get::<_, i64>(0),
                        )?)
                    })
                    .unwrap()
                    > 0
            })
            .count();
        assert_eq!(still, 1, "只有完整可见的那个大 slice 原样保留");
    }

    #[test]
    fn many_disjoint_small_runs_are_not_recompacted_on_every_flush() {
        // 许多互不相连的小段，整理之后还是同样多的段：不该每次刷出都整理重写。
        let env = Env::with_compact_threshold(8);
        let id = env.layer.create().unwrap();
        for i in 0..8u64 {
            env.layer.write_at(id, i * 8, &[1; 2]).unwrap();
            env.layer.flush(id).unwrap();
        }
        let before = env.control.object_ids().len();
        for _ in 0..5 {
            env.layer.write_at(id, 0, &[2; 1]).unwrap();
            env.layer.flush(id).unwrap();
        }
        // 每次刷出多一个 object；slice 堆到能少掉一半阈值时才整理一次（重写 8 段），
        // 而不是每次刷出都重写。
        let added = env.control.object_ids().len() - before;
        assert!(added <= 5 + 8, "新增对象 {added}");
        assert_eq!(env.layer.read_at(id, 0, 2).unwrap(), vec![2, 1]);
    }

    /// 多个线程各写自己的区间并读回，同时有线程在刷出、整理：每个线程任何时候都必须
    /// 读到自己刚写下的内容，最后所有区间都是各自最后一次写入的值。
    #[test]
    fn concurrent_writers_flushers_and_compaction_stay_consistent() {
        use std::sync::atomic::{AtomicBool, Ordering};
        const THREADS: u64 = 4;
        const REGION: u64 = 40;
        const ROUNDS: u64 = 30;
        let env = Env::with_compact_threshold(4);
        env.control().set_delay(Duration::from_micros(200));
        let id = env.layer.create().unwrap();
        let done = AtomicBool::new(false);
        let layer = &env.layer;
        std::thread::scope(|s| {
            let writers: Vec<_> = (0..THREADS)
                .map(|t| {
                    s.spawn(move || {
                        let base = t * REGION;
                        let mut last = 0u8;
                        for round in 0..ROUNDS {
                            last = (round as u8).wrapping_mul(7).wrapping_add(t as u8 + 1);
                            let want = vec![last; REGION as usize];
                            layer.write_at(id, base, &want).unwrap();
                            assert_eq!(
                                layer.read_at(id, base, REGION).unwrap(),
                                want,
                                "写后读 线程 {t} 轮 {round}"
                            );
                            if round % 3 == 0 {
                                layer.flush(id).unwrap();
                                assert_eq!(
                                    layer.read_at(id, base, REGION).unwrap(),
                                    want,
                                    "刷出后读 线程 {t} 轮 {round}"
                                );
                            }
                        }
                        last
                    })
                })
                .collect();
            let background = s.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    layer.flush(id).unwrap();
                    layer.compact_blob(id, true).unwrap();
                }
            });
            // 写线程里的断言失败时也要让后台线程停下，否则测试会挂住。
            let results: Vec<_> = writers.into_iter().map(|h| h.join()).collect();
            done.store(true, Ordering::SeqCst);
            let background = background.join();
            let lasts: Vec<u8> = results.into_iter().map(|r| r.unwrap()).collect();
            background.unwrap();
            layer.flush(id).unwrap();
            for (t, last) in lasts.iter().enumerate() {
                let got = layer.read_at(id, t as u64 * REGION, REGION).unwrap();
                assert_eq!(got, vec![*last; REGION as usize], "最终内容 线程 {t}");
            }
        });
        env.control().set_delay(Duration::ZERO);
        env.visible_accounting().unwrap();
        env.reclaim_everything();
        env.check_no_leaks().unwrap();
    }

    #[test]
    fn delete_does_not_wait_for_a_slow_flush() {
        let env = Env::with_compact_threshold(usize::MAX);
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, &[5; 60]).unwrap();
        env.control().set_delay(Duration::from_millis(40));
        let layer = &env.layer;
        std::thread::scope(|s| {
            let flush = s.spawn(|| layer.flush(id));
            std::thread::sleep(Duration::from_millis(80));
            let start = std::time::Instant::now();
            layer.delete(id).unwrap();
            assert!(
                start.elapsed() < Duration::from_millis(200),
                "delete 等了 {:?}",
                start.elapsed()
            );
            // 进行中的刷出提交时发现 blob 已经不存在，放弃。
            assert_eq!(flush.join().unwrap(), Err(DataError::BlobNotFound));
        });
        env.control().set_delay(Duration::ZERO);
        assert_eq!(env.layer.length(id), Err(DataError::BlobNotFound));
        env.reclaim_everything();
        env.check_no_leaks().unwrap();
        assert_eq!(env.control().object_count(), 0);
    }

    #[test]
    fn truncate_waits_for_the_flush_in_progress() {
        let env = Env::with_compact_threshold(usize::MAX);
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, &[5; 30]).unwrap();
        env.control().set_delay(Duration::from_millis(30));
        let layer = &env.layer;
        std::thread::scope(|s| {
            let flush = s.spawn(|| layer.flush(id));
            std::thread::sleep(Duration::from_millis(40));
            // 刷出还没结束，截断要排在它后面。
            layer.truncate(id, 4).unwrap();
            flush.join().unwrap().unwrap();
        });
        env.control().set_delay(Duration::ZERO);
        assert_eq!(env.layer.length(id).unwrap(), 4);
        assert_eq!(env.layer.read_at(id, 0, 100).unwrap(), vec![5; 4]);
        // 持久的状态也一样：重启之后还是 4 字节。
        let mut env = env;
        env.restart();
        assert_eq!(env.layer.length(id).unwrap(), 4);
        assert_eq!(env.layer.read_at(id, 0, 100).unwrap(), vec![5; 4]);
        env.visible_accounting().unwrap();
        env.reclaim_everything();
        env.check_no_leaks().unwrap();
    }

    #[test]
    fn a_failed_flush_puts_its_data_back_under_newer_writes() {
        let env = Env::with_compact_threshold(usize::MAX);
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, b"aaaaaaaa").unwrap();
        env.control().set_delay(Duration::from_millis(50));
        env.control()
            .fail_next(Op::Put, StorageError::Transient("x".into()), 1);
        let layer = &env.layer;
        std::thread::scope(|s| {
            let flush = s.spawn(|| layer.flush(id));
            std::thread::sleep(Duration::from_millis(15));
            // 刷出进行中的写入，覆盖其中一部分。
            layer.write_at(id, 2, b"XY").unwrap();
            assert_eq!(layer.read_at(id, 0, 8).unwrap(), b"aaXYaaaa");
            assert!(matches!(flush.join().unwrap(), Err(DataError::Storage(_))));
        });
        env.control().set_delay(Duration::ZERO);
        // 失败的刷出把数据退回缓冲，新写入仍然盖在上面。
        assert_eq!(env.layer.read_at(id, 0, 8).unwrap(), b"aaXYaaaa");
        env.layer.flush(id).unwrap();
        assert_eq!(env.layer.read_at(id, 0, 8).unwrap(), b"aaXYaaaa");
    }

    #[test]
    fn a_failed_flush_keeps_the_buffer_for_a_retry() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, b"keep me").unwrap();
        env.control()
            .fail_next(Op::Put, StorageError::Transient("x".into()), 1);
        assert!(env.layer.flush(id).is_err());
        assert_eq!(env.layer.read_at(id, 0, 7).unwrap(), b"keep me");
        env.layer.flush(id).unwrap();
        assert_eq!(env.layer.read_at(id, 0, 7).unwrap(), b"keep me");
    }

    #[test]
    fn a_missing_object_only_breaks_its_own_range() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, &[7; 12]).unwrap();
        env.layer.flush(id).unwrap();
        let first = env.control().object_ids()[0];
        env.control().remove_directly(first);
        let r1 = env.layer.read_at(id, 0, 12);
        assert!(matches!(r1, Err(DataError::ObjectUnavailable(_))), "{r1:?}");
    }

    #[test]
    fn flush_after_delete_leaves_nothing_referencing_the_blob() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, b"x").unwrap();
        env.layer.delete(id).unwrap();
        assert_eq!(env.layer.flush(id), Err(DataError::BlobNotFound));
        env.reclaim_everything();
        env.check_no_leaks().unwrap();
    }

    #[test]
    fn data_survives_reopening_on_a_real_directory() {
        use crate::storage::Config;
        use crate::storage::Driver;
        use crate::storage::local::LocalDirDriver;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meta.db");
        let disk = dir.path().join("disk");
        std::fs::create_dir(&disk).unwrap();
        let config = Config::new().with("path", disk.to_str().unwrap());
        let open = |first: bool| {
            let meta = Arc::new(Meta::open(&db).unwrap());
            if first {
                meta.init_tile_size(TILE_SIZE).unwrap();
            }
            let store = LocalDirDriver.open(&config).unwrap();
            if first {
                store.init(LocationId([1; 16])).unwrap();
            }
            let clock = ManualClock::new(Timestamp(1_000_000));
            let stores: Vec<(LocationId, Arc<dyn ObjectStore>)> =
                vec![(LocationId([1; 16]), Arc::from(store))];
            let options = Options {
                max_object_size: MAX_OBJECT_SIZE,
                ..Options::default()
            };
            DataLayer::new(meta, stores, Arc::new(clock), options).unwrap()
        };
        let data: Vec<u8> = (0..45).collect();
        let id = {
            let layer = open(true);
            let id = layer.create().unwrap();
            layer.write_at(id, 7, &data).unwrap();
            layer.flush(id).unwrap();
            id
            // layer 在这里被丢弃，目录上的独占锁随之释放。
        };
        let layer = open(false);
        assert_eq!(layer.length(id).unwrap(), 52);
        assert_eq!(layer.read_at(id, 7, 45).unwrap(), data);
    }

    #[test]
    fn corrupted_object_is_detected() {
        let env = Env::new();
        let id = env.layer.create().unwrap();
        env.layer.write_at(id, 0, &[1, 2, 3]).unwrap();
        env.layer.flush(id).unwrap();
        // 绕过数据层，换成同长度但内容不同的数据。
        let oid = env.control().object_ids()[0];
        env.control().remove_directly(oid);
        env.store.put(oid, &[9, 9, 9]).unwrap();
        assert_eq!(env.layer.read_at(id, 0, 3), Err(DataError::Corrupt(oid)));
    }
}

#[cfg(test)]
mod backpressure {
    use super::*;

    fn layer_with(per_blob: u64, total: u64) -> (Env, DataLayer) {
        let env = Env::with_compact_threshold(usize::MAX);
        let stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = vec![(
            LocationId([1; 16]),
            env.store.clone() as Arc<dyn ObjectStore>,
        )];
        let options = Options {
            max_object_size: MAX_OBJECT_SIZE,
            compact_slice_threshold: usize::MAX,
            compact_garbage_ratio: 2.0,
            max_dirty_per_blob: per_blob,
            max_dirty_total: total,
            ..Options::default()
        };
        let layer = DataLayer::new(
            env.meta.clone(),
            stores,
            Arc::new(env.clock.clone()),
            options,
        )
        .unwrap();
        (env, layer)
    }

    #[test]
    fn a_big_sequential_write_is_flushed_along_the_way_and_reads_back() {
        let (_env, layer) = layer_with(100, u64::MAX);
        let id = layer.create().unwrap();
        let mut want = Vec::new();
        let mut peak = 0;
        for i in 0..200u32 {
            let chunk: Vec<u8> = (0..10).map(|j| (i * 10 + j) as u8).collect();
            layer.write_at(id, want.len() as u64, &chunk).unwrap();
            want.extend_from_slice(&chunk);
            peak = peak.max(layer.dirty_bytes());
        }
        assert!(peak <= 110, "缓冲应被限制在软上限附近，实际峰值 {peak}");
        assert_eq!(layer.read_at(id, 0, 3000).unwrap(), want);
        layer.flush(id).unwrap();
        assert_eq!(layer.dirty_bytes(), 0);
        assert_eq!(layer.read_at(id, 0, 3000).unwrap(), want);
    }

    #[test]
    fn the_total_limit_flushes_the_largest_buffer_across_blobs() {
        let (_env, layer) = layer_with(u64::MAX, 100);
        let ids: Vec<_> = (0..5).map(|_| layer.create().unwrap()).collect();
        let mut peak = 0;
        for round in 0..20u8 {
            for (n, id) in ids.iter().enumerate() {
                layer
                    .write_at(*id, round as u64 * 8, &[n as u8 + round; 8])
                    .unwrap();
                peak = peak.max(layer.dirty_bytes());
            }
        }
        assert!(peak <= 108, "总量应被限制在上限附近，实际峰值 {peak}");
        for (n, id) in ids.iter().enumerate() {
            let got = layer.read_at(*id, 0, 200).unwrap();
            assert_eq!(got.len(), 160);
            assert_eq!(got[8 * 19], n as u8 + 19);
        }
    }

    #[test]
    fn when_flushing_keeps_failing_writes_are_refused_instead_of_growing_memory() {
        let (env, layer) = layer_with(50, u64::MAX);
        let id = layer.create().unwrap();
        env.control()
            .fail_next(Op::Put, StorageError::Transient("x".into()), 1000);
        let mut accepted = 0u64;
        let mut refused = false;
        for i in 0..100u64 {
            match layer.write_at(id, i * 10, &[7; 10]) {
                Ok(()) => accepted += 10,
                Err(DataError::BufferFull) => {
                    refused = true;
                    break;
                }
                Err(e) => panic!("{e}"),
            }
        }
        assert!(refused, "应该在缓冲到硬上限后拒绝写入");
        assert!(
            (100..=120).contains(&layer.dirty_bytes()),
            "{}",
            layer.dirty_bytes()
        );
        // 被接受的数据没有丢，存储恢复之后可以刷出。
        env.control().clear_failures();
        layer.flush(id).unwrap();
        assert_eq!(
            layer.read_at(id, 0, 2000).unwrap(),
            vec![7; accepted as usize]
        );
        layer.write_at(id, accepted, &[8; 10]).unwrap();
    }

    /// 小上限下多个线程同时写：写入线程自己触发刷出和等待，内容仍然正确，记账最后归零。
    #[test]
    fn concurrent_writers_under_tiny_limits_stay_correct() {
        let (_env, layer) = layer_with(40, 120);
        let ids: Vec<_> = (0..4).map(|_| layer.create().unwrap()).collect();
        let layer = &layer;
        std::thread::scope(|s| {
            for (n, id) in ids.iter().enumerate() {
                s.spawn(move || {
                    for i in 0..60u64 {
                        layer
                            .write_at(*id, i * 7, &[(n as u8) * 50 + (i % 40) as u8; 7])
                            .unwrap();
                        if i % 9 == 0 {
                            let got = layer.read_at(*id, i * 7, 7).unwrap();
                            assert_eq!(got, vec![(n as u8) * 50 + (i % 40) as u8; 7]);
                        }
                    }
                });
            }
        });
        for (n, id) in ids.iter().enumerate() {
            layer.flush(*id).unwrap();
            let got = layer.read_at(*id, 0, 1000).unwrap();
            assert_eq!(got.len(), 420);
            for i in 0..60usize {
                assert_eq!(got[i * 7], (n as u8) * 50 + (i % 40) as u8);
            }
        }
        assert_eq!(layer.dirty_bytes(), 0);
    }

    #[test]
    fn accounting_returns_to_zero_after_truncate_delete_and_failed_flushes() {
        let (env, layer) = layer_with(u64::MAX, u64::MAX);
        let a = layer.create().unwrap();
        let b = layer.create().unwrap();
        layer.write_at(a, 0, &[1; 40]).unwrap();
        layer.write_at(b, 0, &[2; 30]).unwrap();
        assert_eq!(layer.dirty_bytes(), 70);
        layer.truncate(a, 10).unwrap();
        assert_eq!(layer.dirty_bytes(), 40);
        env.control()
            .fail_next(Op::Put, StorageError::Transient("x".into()), 1);
        assert!(layer.flush(b).is_err());
        assert_eq!(
            layer.dirty_bytes(),
            40,
            "失败的刷出把数据退回缓冲，总量不变"
        );
        layer.delete(b).unwrap();
        assert_eq!(layer.dirty_bytes(), 10);
        layer.flush(a).unwrap();
        assert_eq!(layer.dirty_bytes(), 0);
    }
}
