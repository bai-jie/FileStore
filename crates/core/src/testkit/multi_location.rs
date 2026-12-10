//! 多个存储位置：写多份、读时回退、调和器补副本和清理多余副本。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;

use crate::clock::{ManualClock, Timestamp};
use crate::data::{BlobId, DataError, DataLayer, Options};
use crate::meta::Meta;
use crate::placement::{
    CacheSpec, Intent, LocationInfo, Locations, Observed, Policy, PolicyProvider, Requirement,
    Selector, WriteAck,
};
use crate::storage::memory::{Control, MemoryStore, Op};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};

const TILE_SIZE: u64 = 16;

pub fn lid(n: usize) -> LocationId {
    LocationId([n as u8 + 1; 16])
}

struct SharedView(Arc<Mutex<Vec<LocationInfo>>>);

impl Locations for SharedView {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0.lock().unwrap().clone()
    }
}

struct SharedPolicy(Arc<Mutex<Policy>>);

impl PolicyProvider for SharedPolicy {
    fn policy_of(&self, _: BlobId) -> Policy {
        self.0.lock().unwrap().clone()
    }
}

pub struct Multi {
    pub meta: Arc<Meta>,
    pub layer: DataLayer,
    pub clock: ManualClock,
    pub controls: Vec<Control>,
    view: Arc<Mutex<Vec<LocationInfo>>>,
    policy: Arc<Mutex<Policy>>,
}

impl Multi {
    /// `n` 个位置，标签 `disk` 依次为 a、a、b、b……
    pub fn new(n: usize, policy: Policy) -> Self {
        Self::with_times(
            n,
            policy,
            Duration::from_secs(600),
            Duration::from_secs(300),
        )
    }

    /// 指定登记的租约和回收的宽限期。
    pub fn with_times(n: usize, policy: Policy, lease: Duration, gc_grace: Duration) -> Self {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init_tile_size(TILE_SIZE).unwrap();
        let clock = ManualClock::new(Timestamp(1_000_000));
        let mut stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = Vec::new();
        let mut controls = Vec::new();
        let mut infos = Vec::new();
        for i in 0..n {
            let (store, control) = MemoryStore::standalone(None);
            stores.push((lid(i), Arc::new(store)));
            controls.push(control);
            infos.push(
                LocationInfo::new(lid(i), &format!("loc{i}"))
                    .tag("disk", if i / 2 == 0 { "a" } else { "b" }),
            );
        }
        let view = Arc::new(Mutex::new(infos));
        let policy = Arc::new(Mutex::new(policy));
        let options = Options {
            max_object_size: 6,
            compact_slice_threshold: usize::MAX,
            compact_garbage_ratio: 2.0,
            // 模型假定没刷出的写入留在缓冲里，所以关掉自动刷出。
            max_dirty_per_blob: u64::MAX,
            max_dirty_total: u64::MAX,
            lease,
            gc_grace,
        };
        let layer = DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options)
            .unwrap()
            .with_policy(Arc::new(SharedPolicy(policy.clone())))
            .with_locations(Arc::new(SharedView(view.clone())));
        Multi {
            meta,
            layer,
            clock,
            controls,
            view,
            policy,
        }
    }

    pub fn set_policy(&self, p: Policy) {
        *self.policy.lock().unwrap() = p;
    }

    pub fn edit_location(&self, i: usize, f: impl FnOnce(&mut LocationInfo)) {
        f(&mut self.view.lock().unwrap()[i]);
    }

    /// 同时改变视图里的在线状态和存储本身的可达性。
    pub fn set_offline(&self, i: usize, offline: bool) {
        self.controls[i].set_offline(offline);
        self.edit_location(i, |l| {
            l.observed = if offline {
                Observed::Offline
            } else {
                Observed::Online
            };
        });
    }

    pub fn replicas(&self) -> BTreeMap<ObjectId, BTreeSet<LocationId>> {
        self.meta
            .with(|c| {
                let mut stmt = c.prepare("SELECT object_id, location_id FROM replicas")?;
                let rows = stmt.query_map([], |r| {
                    Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
                })?;
                let mut m: BTreeMap<ObjectId, BTreeSet<LocationId>> = BTreeMap::new();
                for row in rows {
                    let (o, l) = row?;
                    m.entry(ObjectId(o.try_into().unwrap()))
                        .or_default()
                        .insert(LocationId(l.try_into().unwrap()));
                }
                Ok(m)
            })
            .unwrap()
    }

    pub fn reclaim_everything(&self) {
        self.clock.advance(Duration::from_secs(3600));
        self.layer.reclaim().unwrap();
    }

    /// 每个位置里的文件恰好等于元数据里记录在该位置的副本，待删除表为空。
    pub fn check_consistent(&self) -> Result<(), String> {
        let recorded = self.replicas();
        for (i, control) in self.controls.iter().enumerate() {
            let want: HashSet<ObjectId> = recorded
                .iter()
                .filter(|(_, locs)| locs.contains(&lid(i)))
                .map(|(o, _)| *o)
                .collect();
            let have: HashSet<ObjectId> = control.object_ids().into_iter().collect();
            if want != have {
                return Err(format!(
                    "位置 {i}：记录 {} 个，实际 {} 个",
                    want.len(),
                    have.len()
                ));
            }
        }
        let queued: i64 = self
            .meta
            .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM gc_queue", [], |r| r.get(0))?))
            .unwrap();
        if queued != 0 {
            return Err(format!("待删除表还有 {queued} 条"));
        }
        Ok(())
    }
}

fn copies(n: usize) -> Policy {
    Policy {
        durable: vec![Requirement::n_of(n, Selector::any())],
        write_ack: WriteAck::All,
        read_cache: None,
        write_cache: None,
    }
}

#[test]
fn writes_the_required_number_of_replicas_and_reads_survive_one_going_offline() {
    let m = Multi::new(3, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"hello world, twice").unwrap();
    m.layer.flush(id).unwrap();
    for locs in m.replicas().values() {
        assert_eq!(locs.len(), 2);
    }
    // 任何一个位置离线，数据都还读得到。
    for i in 0..3 {
        m.set_offline(i, true);
        assert_eq!(m.layer.read_at(id, 0, 100).unwrap(), b"hello world, twice");
        m.set_offline(i, false);
    }
    m.check_consistent().unwrap();
}

#[test]
fn a_write_that_cannot_reach_all_required_locations_fails_and_can_be_retried() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    assert!(m.layer.flush(id).is_err());
    // 数据还在缓冲里，可读。
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
    m.layer.flush(id).unwrap();
    m.reclaim_everything();
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 6).unwrap(), b"abcdef");
}

#[test]
fn at_least_one_acknowledges_early_and_the_reconciler_fills_in_the_rest() {
    let mut p = copies(2);
    p.write_ack = WriteAck::AtLeast(1);
    let m = Multi::new(2, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.controls[1].fail_next(Op::Put, StorageError::Transient("x".into()), 1);
    m.layer.flush(id).unwrap();
    assert!(m.replicas().values().all(|l| l.len() == 1));
    let r = m.layer.reconcile().unwrap();
    assert_eq!((r.copied, r.failed, r.unsatisfied), (1, 0, 0));
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.reclaim_everything();
    m.check_consistent().unwrap();
}

#[test]
fn raising_and_lowering_the_copy_count_adds_and_removes_replicas() {
    let m = Multi::new(3, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789ab").unwrap();
    m.layer.flush(id).unwrap();

    m.set_policy(copies(3));
    let r = m.layer.reconcile().unwrap();
    assert!(r.copied > 0 && r.removed == 0);
    assert!(m.replicas().values().all(|l| l.len() == 3));

    m.set_policy(copies(1));
    let r = m.layer.reconcile().unwrap();
    assert!(r.removed > 0);
    // 宽限期内物理文件还在，读不受影响。
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"0123456789ab");
    m.reclaim_everything();
    assert!(m.replicas().values().all(|l| l.len() == 1));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"0123456789ab");
    // 再调和一次什么都不做。
    assert_eq!(m.layer.reconcile().unwrap().copied, 0);
}

#[test]
fn a_draining_location_is_emptied_after_data_is_copied_elsewhere() {
    let m = Multi::new(2, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789ab").unwrap();
    m.layer.flush(id).unwrap();
    let on = m
        .replicas()
        .values()
        .next()
        .unwrap()
        .iter()
        .next()
        .copied()
        .unwrap();
    let from = (0..2).find(|i| lid(*i) == on).unwrap();
    m.edit_location(from, |l| l.intent = Intent::Draining);
    m.layer.reconcile().unwrap();
    m.reclaim_everything();
    assert!(
        m.replicas()
            .values()
            .all(|l| l.len() == 1 && !l.contains(&on))
    );
    assert_eq!(m.controls[from].object_count(), 0);
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"0123456789ab");
    m.check_consistent().unwrap();
}

#[test]
fn surplus_replicas_are_kept_while_a_required_one_is_unreachable() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.layer.flush(id).unwrap();
    // 需求降到一份，但存着数据的两个位置里，有一个所在的位置被排空、另一个离线：
    // 不能把唯一读得到的副本删掉。
    m.set_policy(copies(1));
    m.set_offline(0, true);
    m.edit_location(1, |l| l.intent = Intent::Draining);
    let r = m.layer.reconcile().unwrap();
    assert_eq!(r.removed, 0);
    assert_eq!(m.replicas().values().next().unwrap().len(), 2);
}

#[test]
fn spread_requirement_puts_replicas_on_different_disks() {
    let p = Policy {
        durable: vec![Requirement::n_of(2, Selector::any()).spread_over("disk")],
        write_ack: WriteAck::All,
        read_cache: None,
        write_cache: None,
    };
    let m = Multi::new(4, p);
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefgh").unwrap();
    m.layer.flush(id).unwrap();
    for locs in m.replicas().values() {
        let disks: BTreeSet<usize> = locs.iter().map(|l| (l.0[0] as usize - 1) / 2).collect();
        assert_eq!(disks.len(), 2);
    }
}

#[test]
fn an_unsatisfiable_policy_is_reported_not_hidden() {
    let m = Multi::new(1, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abc").unwrap();
    // 只有一个位置：能放一份。写策略要求全部持久副本，所以刷出失败而不是悄悄降级。
    // 此处按规划，目标数为 1，达成；调和器报告未满足。
    m.layer.flush(id).unwrap();
    let r = m.layer.reconcile().unwrap();
    assert_eq!(r.unsatisfied, 1);
}

#[derive(Clone, Debug)]
enum Step {
    Write { off: u64, data: Vec<u8> },
    Flush,
    Truncate(u64),
    Policy(usize),
    Offline(usize, bool),
    Drain(usize, bool),
    Reconcile,
    Reclaim,
    Compact,
}

fn arb_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => (0u64..40, prop::collection::vec(any::<u8>(), 1..14))
            .prop_map(|(off, data)| Step::Write { off, data }),
        3 => Just(Step::Flush),
        1 => (0u64..50).prop_map(Step::Truncate),
        2 => (1usize..4).prop_map(Step::Policy),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Offline(i, b)),
        2 => (0usize..4, any::<bool>()).prop_map(|(i, b)| Step::Drain(i, b)),
        3 => Just(Step::Reconcile),
        2 => Just(Step::Reclaim),
        1 => Just(Step::Compact),
    ]
}

fn run(steps: &[Step]) -> Result<(), String> {
    let m = Multi::new(4, copies(1));
    let id = m.layer.create().unwrap();
    let mut model: Vec<u8> = Vec::new();
    for (n, step) in steps.iter().enumerate() {
        match step {
            Step::Write { off, data } => {
                m.layer
                    .write_at(id, *off, data)
                    .map_err(|e| format!("{n} write {e}"))?;
                let end = *off as usize + data.len();
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[*off as usize..end].copy_from_slice(data);
            }
            Step::Flush => {
                // 位置离线或被排空时刷出可以失败，但失败后内容必须不变。
                let _ = m.layer.flush(id);
            }
            Step::Truncate(len) => match m.layer.truncate(id, *len) {
                Ok(()) => model.resize(*len as usize, 0),
                Err(DataError::NoLocation) | Err(DataError::Storage(_)) => {}
                Err(e) => return Err(format!("{n} truncate {e}")),
            },
            Step::Policy(k) => m.set_policy(copies(*k)),
            Step::Offline(i, b) => m.set_offline(*i, *b),
            Step::Drain(i, b) => m.edit_location(*i, |l| {
                l.intent = if *b {
                    Intent::Draining
                } else {
                    Intent::Enabled
                }
            }),
            Step::Reconcile => {
                m.layer
                    .reconcile()
                    .map_err(|e| format!("{n} reconcile {e}"))?;
            }
            Step::Reclaim => {
                m.clock.advance(Duration::from_secs(3600));
                m.layer.reclaim().map_err(|e| format!("{n} reclaim {e}"))?;
            }
            Step::Compact => {
                let _ = m.layer.compact_blob(id, true);
            }
        }
        // 读：数据层在可读时必须给出模型的内容；读不到只能是“暂不可用”，不能是错的内容。
        match m.layer.read_at(id, 0, model.len() as u64 + 5) {
            Ok(got) => {
                if got != model {
                    return Err(format!("{n} 读到的内容与模型不同 {step:?}"));
                }
            }
            Err(DataError::ObjectUnavailable(_)) => {}
            Err(e) => return Err(format!("{n} read {e}")),
        }
    }
    // 收尾：全部恢复、写出、调和到稳定，内容和副本分布都必须正确。
    for i in 0..4 {
        m.set_offline(i, false);
        m.edit_location(i, |l| l.intent = Intent::Enabled);
    }
    m.set_policy(copies(2));
    m.layer.flush(id).map_err(|e| format!("收尾 flush {e}"))?;
    for _ in 0..3 {
        m.layer
            .reconcile()
            .map_err(|e| format!("收尾 reconcile {e}"))?;
        m.clock.advance(Duration::from_secs(3600));
        m.layer.reclaim().map_err(|e| e.to_string())?;
    }
    let got = m
        .layer
        .read_at(id, 0, model.len() as u64 + 5)
        .map_err(|e| format!("收尾读 {e}"))?;
    if got != model {
        return Err("收尾内容不同".into());
    }
    for (o, locs) in m.replicas() {
        if locs.len() != 2 {
            return Err(format!("object {o:?} 有 {} 份副本，期望 2", locs.len()));
        }
    }
    m.check_consistent()
}

proptest! {
    #[test]
    fn random_placement_changes_never_lose_or_corrupt_data(
        steps in prop::collection::vec(arb_step(), 1..40)
    ) {
        run(&steps).map_err(TestCaseError::fail)?;
    }
}

#[test]
fn check_finds_missing_and_corrupt_replicas_and_repair_plus_reconcile_restores_them() {
    let m = Multi::new(3, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"0123456789abcdef0123").unwrap();
    m.layer.flush(id).unwrap();
    let clean = m.layer.check(false).unwrap();
    assert_eq!(
        (clean.missing.len(), clean.corrupt.len(), clean.lost.len()),
        (0, 0, 0)
    );
    assert!(clean.checked >= 6);

    // 一个副本的文件消失，另一个 object 的一份副本内容被改坏。
    let reps = m.replicas();
    let mut it = reps.iter();
    let (o1, l1) = it.next().unwrap();
    let (o2, l2) = it.next().unwrap();
    let a = *l1.iter().next().unwrap();
    let b = *l2.iter().next().unwrap();
    assert!(m.controls[a.0[0] as usize - 1].remove_directly(*o1));
    m.controls[b.0[0] as usize - 1].overwrite_directly(*o2, b"garbage".to_vec());

    let found = m.layer.check(false).unwrap();
    assert_eq!(found.missing, vec![(*o1, a)]);
    assert_eq!(found.corrupt, vec![(*o2, b)]);
    assert!(found.lost.is_empty());
    assert_eq!(found.repaired, 0);
    // 内容读取仍然正确（回退到好的副本）。
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdef0123");

    let fixed = m.layer.check(true).unwrap();
    assert_eq!(fixed.repaired, 2);
    // 损坏的旧文件还留在原位置时，调和器不会把它当成新副本；回收之后再补。
    for _ in 0..3 {
        m.layer.reconcile().unwrap();
        m.reclaim_everything();
    }
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.check_consistent().unwrap();
    let again = m.layer.check(false).unwrap();
    assert_eq!((again.missing.len(), again.corrupt.len()), (0, 0));
    assert_eq!(m.layer.read_at(id, 0, 20).unwrap(), b"0123456789abcdef0123");
}

#[test]
fn check_reports_lost_objects_and_leaves_their_records_alone() {
    let m = Multi::new(2, copies(1));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.layer.flush(id).unwrap();
    let (o, locs) = m.replicas().into_iter().next().unwrap();
    let l = *locs.iter().next().unwrap();
    assert!(m.controls[l.0[0] as usize - 1].remove_directly(o));
    let r = m.layer.check(true).unwrap();
    assert_eq!(r.lost, vec![o]);
    assert_eq!(r.repaired, 0);
    assert_eq!(m.replicas()[&o].len(), 1);
    assert!(matches!(
        m.layer.read_at(id, 0, 6),
        Err(DataError::ObjectUnavailable(_))
    ));
}

#[test]
fn check_does_not_call_an_object_lost_while_a_location_is_unreachable() {
    let m = Multi::new(2, copies(2));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdef").unwrap();
    m.layer.flush(id).unwrap();
    let (o, _) = m.replicas().into_iter().next().unwrap();
    assert!(m.controls[0].remove_directly(o));
    m.set_offline(1, true);
    let r = m.layer.check(true).unwrap();
    assert!(r.lost.is_empty());
    assert_eq!(
        r.repaired, 0,
        "唯一核对过的是坏的，另一份读不到，不能动记录"
    );
    assert!(r.unreachable >= 1);
}

/// 写、刷出、整理、调和、回收同时进行，策略在 1 份和 2 份之间来回切换：
/// 每个线程始终读到自己写下的内容，最后副本分布和文件都一致。
#[test]
fn concurrent_writes_compaction_reconcile_and_reclaim_stay_consistent() {
    use std::sync::atomic::{AtomicBool, Ordering};
    // 租约和宽限期远长于任何一次操作；后台每圈让模拟时钟走一分钟，回收仍会有进展。
    let hour = Duration::from_secs(3600);
    let m = Multi::with_times(3, copies(2), hour, hour);
    let id = m.layer.create().unwrap();
    let done = AtomicBool::new(false);
    let layer = &m.layer;
    let m = &m;
    std::thread::scope(|s| {
        let writers: Vec<_> = (0..3u64)
            .map(|t| {
                s.spawn(move || {
                    let mut last = 0u8;
                    for round in 0..25u64 {
                        last = (round as u8).wrapping_mul(5).wrapping_add(t as u8 + 1);
                        let want = vec![last; 30];
                        layer.write_at(id, t * 30, &want).unwrap();
                        assert_eq!(layer.read_at(id, t * 30, 30).unwrap(), want);
                        if round % 4 == 0 {
                            layer.flush(id).unwrap();
                            assert_eq!(layer.read_at(id, t * 30, 30).unwrap(), want);
                        }
                    }
                    last
                })
            })
            .collect();
        let background = s.spawn(|| {
            let mut n = 0;
            while !done.load(Ordering::SeqCst) {
                n += 1;
                m.set_policy(copies(1 + n % 2));
                layer.flush(id).unwrap();
                layer.compact_blob(id, true).unwrap();
                layer.reconcile().unwrap();
                m.clock.advance(Duration::from_secs(60));
                layer.reclaim().unwrap();
            }
        });
        let results: Vec<_> = writers.into_iter().map(|h| h.join()).collect();
        done.store(true, Ordering::SeqCst);
        let background = background.join();
        let lasts: Vec<u8> = results.into_iter().map(|r| r.unwrap()).collect();
        background.unwrap();
        layer.flush(id).unwrap();
        for (t, last) in lasts.iter().enumerate() {
            assert_eq!(
                layer.read_at(id, t as u64 * 30, 30).unwrap(),
                vec![*last; 30]
            );
        }
    });
    m.set_policy(copies(2));
    for _ in 0..3 {
        m.layer.reconcile().unwrap();
        m.reclaim_everything();
    }
    assert!(m.replicas().values().all(|l| l.len() == 2));
    m.check_consistent().unwrap();
}

fn cached(read: bool, write: bool) -> Policy {
    let spec = CacheSpec {
        requirement: Requirement::n_of(1, Selector::tag("disk", "a")),
        ttl: Duration::from_secs(100),
    };
    Policy {
        durable: vec![Requirement::n_of(1, Selector::tag("disk", "b"))],
        write_ack: if write {
            WriteAck::CacheDone
        } else {
            WriteAck::All
        },
        read_cache: read.then(|| spec.clone()),
        write_cache: write.then_some(spec),
    }
}

fn on_disk(m: &Multi, disk: &str) -> usize {
    let want: Vec<LocationId> = if disk == "a" {
        vec![lid(0), lid(1)]
    } else {
        vec![lid(2), lid(3)]
    };
    m.replicas()
        .values()
        .flat_map(|s| s.iter())
        .filter(|l| want.contains(l))
        .count()
}

#[test]
fn reading_builds_a_cache_replica_that_survives_the_durable_one_going_offline_and_then_expires() {
    let m = Multi::new(4, cached(true, false));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"hello world").unwrap();
    m.layer.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    // 读一次：排队，建缓存副本。
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    assert!(m.layer.run_cache_jobs(10) > 0);
    assert_eq!(on_disk(&m, "a"), 2);
    // 调和不会把缓存副本当多余的删掉，也不会因为它而少建持久副本。
    m.layer.reconcile().unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (2, 2));
    // 持久位置离线，缓存副本还能读。
    m.set_offline(2, true);
    m.set_offline(3, true);
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    m.set_offline(2, false);
    m.set_offline(3, false);
    // 没到期不淘汰；读取续期；到期且没人读才淘汰。
    m.clock.advance(Duration::from_secs(60));
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
    m.layer.flush_touches();
    m.clock.advance(Duration::from_secs(60));
    assert_eq!(m.layer.evict_expired().unwrap(), 0, "读过之后续期了");
    m.clock.advance(Duration::from_secs(200));
    assert_eq!(m.layer.evict_expired().unwrap(), 2);
    m.clock.advance(Duration::from_secs(600));
    m.layer.reclaim().unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 11).unwrap(), b"hello world");
}

#[test]
fn write_cache_acknowledges_early_is_never_evicted_until_durable_copies_exist() {
    let m = Multi::new(4, cached(false, true));
    let id = m.layer.create().unwrap();
    m.layer.write_at(id, 0, b"abcdefghijkl").unwrap();
    // 持久位置全部离线时写入也成功：数据先落在缓存位置。
    m.set_offline(2, true);
    m.set_offline(3, true);
    m.layer.flush(id).unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (2, 0));
    assert_eq!(m.layer.cache_only_objects().unwrap().len(), 2);
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"abcdefghijkl");
    // 过期了也不能淘汰：这是数据的唯一副本。
    m.clock.advance(Duration::from_secs(1000));
    assert_eq!(m.layer.evict_expired().unwrap(), 0);
    m.layer.reconcile().unwrap();
    assert_eq!(on_disk(&m, "b"), 0, "持久位置仍然离线");
    // 持久位置回来后调和补上持久副本，之后缓存副本才可以淘汰。
    m.set_offline(2, false);
    m.set_offline(3, false);
    m.layer.reconcile().unwrap();
    assert_eq!(on_disk(&m, "b"), 2);
    assert!(m.layer.cache_only_objects().unwrap().is_empty());
    assert_eq!(m.layer.evict_expired().unwrap(), 2);
    m.clock.advance(Duration::from_secs(600));
    m.layer.reclaim().unwrap();
    assert_eq!((on_disk(&m, "a"), on_disk(&m, "b")), (0, 2));
    m.check_consistent().unwrap();
    assert_eq!(m.layer.read_at(id, 0, 12).unwrap(), b"abcdefghijkl");
}
