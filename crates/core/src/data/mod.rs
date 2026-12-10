//! 数据层：保存和维护 blob。
//!
//! 当前是最小版本：写缓冲、`Flush` 切分成 object 写入存储位置并在一个事务里切换元数据、
//! 读时解析 slice 遮蔽、截断、删除，以及最小的回收。没有整理、副本调和、缓存，
//! 写入固定选第一个可用的存储位置。

mod cache;
mod check;
mod compact;
mod error;
mod extents;
mod reconcile;
mod resolve;

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction, params};

use crate::clock::Clock;
use crate::meta::Meta;
use crate::placement::{
    FixedPolicy, LocationInfo, Locations, Policy, PolicyProvider, WriteAck, plan,
};
use crate::storage::{LocationId, ObjectId, ObjectStore, StorageError};
use crate::util::random16;

pub use check::CheckReport;
pub use compact::CompactOutcome;
pub use error::DataError;
use extents::Extents;
pub use reconcile::ReconcileReport;
use resolve::{SliceSpan, resolve};

/// blob 的 id：128 位随机数，由 [`DataLayer::create`] 生成。
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlobId(pub [u8; 16]);

impl BlobId {
    /// 解析 32 个十六进制字符。
    pub fn parse(s: &str) -> Option<BlobId> {
        crate::util::parse_hex16(s).map(BlobId)
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in &self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlobId({self})")
    }
}

/// 数据层的运行参数。创建文件系统时定死的 `tile_size` 不在这里，它存在元数据库里。
#[derive(Clone, Debug)]
pub struct Options {
    /// 写入时 object 的大小上限。
    pub max_object_size: u64,
    /// 待删除表里的登记，从登记起多久后才允许被回收（写入的租约）。
    pub lease: Duration,
    /// 不再被引用的 object，多久后才物理删除（给正在读的人留的宽限期）。
    pub gc_grace: Duration,
    /// 一个 tile 内的 slice 数达到这个值就值得整理。
    pub compact_slice_threshold: usize,
    /// 一个 tile 内被遮蔽或截掉的字节占比达到这个值就值得整理。
    pub compact_garbage_ratio: f64,
    /// 一个 blob 的脏缓冲达到这个字节数，写入的线程就把它刷出去；达到两倍而刷出又失败时拒绝写入。
    pub max_dirty_per_blob: u64,
    /// 所有 blob 的未提交数据总和超过这个字节数，写入的线程先刷出最大的缓冲、必要时等待。
    pub max_dirty_total: u64,
}

impl Default for Options {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            max_object_size: 8 * 1024 * 1024,
            lease: Duration::from_secs(10 * 60),
            gc_grace: Duration::from_secs(5 * 60),
            compact_slice_threshold: 16,
            compact_garbage_ratio: 0.5,
            max_dirty_per_blob: 32 << 20,
            max_dirty_total: 256 << 20,
        }
    }
}

/// 测试挂钩的类型。
#[cfg(test)]
pub(crate) type TestHook = Box<dyn Fn(&DataLayer) + Send>;

struct BlobState {
    /// 包含尚未提交的写入的长度。
    length: u64,
    /// 接收新的写入。
    dirty: Extents,
    /// 正在刷出、尚未提交的数据。
    flushing: Option<Arc<Extents>>,
    /// 已被 `delete` 删除。持有旧句柄、刚拿到锁的调用据此返回“不存在”。
    deleted: bool,
    /// 已经计入全局未提交总量的字节数（脏缓冲加刷出中缓冲）。
    accounted: u64,
}

/// 一个 blob 在内存里的全部状态。
///
/// 加锁顺序：`gate`，然后 `state`，然后元数据库；不能反过来。
struct Blob {
    state: Mutex<BlobState>,
    /// 串行化同一个 blob 的刷出和截断：后一个要等前一个提交完成。
    /// 刷出的物理写入在持有 `gate`、不持有 `state` 时进行，所以不会挡住新的写入。
    gate: Mutex<()>,
}

pub struct DataLayer {
    meta: Arc<Meta>,
    stores: std::sync::RwLock<Vec<(LocationId, Arc<dyn ObjectStore>)>>,
    policy: Arc<dyn PolicyProvider>,
    view: Arc<dyn Locations>,
    clock: Arc<dyn Clock>,
    tile_size: u64,
    options: Options,
    blobs: Mutex<HashMap<BlobId, Arc<Blob>>>,
    /// 所有 blob 里未提交的数据总字节数；减少时通知等待的写入者。
    dirty_total: Mutex<u64>,
    dirty_drained: std::sync::Condvar,
    /// 最近从缓存副本读取的时间，批量写进元数据库续期。
    touches: Mutex<HashMap<(ObjectId, LocationId), crate::clock::Timestamp>>,
    /// 等待建读缓存的 object（有上限，去重）。
    cache_jobs: Mutex<cache::Jobs>,
    /// 测试挂钩：整理写完新 object、提交之前调用，用来制造并发的改动。
    #[cfg(test)]
    pub(crate) after_compact_upload: Mutex<Option<TestHook>>,
}

fn ts(t: crate::clock::Timestamp) -> i64 {
    t.0 as i64
}

impl DataLayer {
    /// `meta` 里必须已经写入 `tile_size`。`stores` 是可用的存储位置，写入按顺序选第一个可写的。
    pub fn new(
        meta: Arc<Meta>,
        stores: Vec<(LocationId, Arc<dyn ObjectStore>)>,
        clock: Arc<dyn Clock>,
        options: Options,
    ) -> Result<Self, DataError> {
        let tile_size = meta
            .tile_size()?
            .ok_or_else(|| DataError::Meta("元数据库还没有初始化 tile_size".into()))?;
        if tile_size == 0 || options.max_object_size == 0 {
            return Err(DataError::Meta(
                "tile_size 和 max_object_size 必须大于零".into(),
            ));
        }
        let view: Arc<dyn Locations> =
            Arc::new(AllOnline(stores.iter().map(|(id, _)| *id).collect()));
        Ok(Self {
            meta,
            stores: std::sync::RwLock::new(stores),
            policy: Arc::new(FixedPolicy(Policy::single_copy_anywhere())),
            view,
            clock,
            tile_size,
            options,
            blobs: Mutex::default(),
            dirty_total: Mutex::new(0),
            dirty_drained: std::sync::Condvar::new(),
            touches: Mutex::default(),
            cache_jobs: Mutex::default(),
            #[cfg(test)]
            after_compact_upload: Mutex::new(None),
        })
    }

    /// 换掉策略提供方（默认是“一份、任意位置、写完才回报”）。
    pub fn with_policy(mut self, policy: Arc<dyn PolicyProvider>) -> Self {
        self.policy = policy;
        self
    }

    /// 换掉位置视图（默认是所有已接入的位置，全部启用、在线、没有标签）。
    pub fn with_locations(mut self, view: Arc<dyn Locations>) -> Self {
        self.view = view;
        self
    }

    pub fn tile_size(&self) -> u64 {
        self.tile_size
    }

    // ---- blob 的生命周期 ----

    pub fn create(&self) -> Result<BlobId, DataError> {
        self.meta.with(|c| {
            let tx = c.transaction()?;
            let id = self.create_in(&tx)?;
            tx.commit()?;
            Ok(id)
        })
    }

    /// 在调用方的事务里创建 blob，让上层把 blob 和引用它的记录放进同一次提交。
    pub fn create_in(&self, tx: &Transaction<'_>) -> Result<BlobId, DataError> {
        let id = BlobId(random16());
        tx.execute(
            "INSERT INTO blobs(blob_id, length, created_at) VALUES(?1, 0, ?2)",
            params![id.0.as_slice(), ts(self.clock.now())],
        )?;
        Ok(id)
    }

    pub fn list(&self) -> Result<Vec<BlobId>, DataError> {
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT blob_id FROM blobs WHERE delete_started_at IS NULL ORDER BY blob_id",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(BlobId(to16(row?)?));
            }
            Ok(out)
        })
    }

    /// 所有已接入存储位置的总空间和可用空间（只算报告了数值的位置，查询失败的跳过）。
    pub fn capacity(&self) -> (u64, u64) {
        let (mut total, mut free) = (0u64, 0u64);
        let stores = self.stores.read().unwrap().clone();
        for (_, store) in &stores {
            if let Ok(st) = store.stat() {
                total = total.saturating_add(st.total.unwrap_or(0));
                free = free.saturating_add(st.free.unwrap_or(0));
            }
        }
        (total, free)
    }

    /// 刷出所有有未提交数据的 blob，返回失败的个数。卸载或退出之前调用。
    pub fn flush_all(&self) -> usize {
        let ids: Vec<BlobId> = self.blobs.lock().unwrap().keys().copied().collect();
        ids.into_iter()
            .filter(|id| !matches!(self.flush(*id), Ok(()) | Err(DataError::BlobNotFound)))
            .count()
    }

    /// 删除 blob。之后对它的所有调用返回“不存在”；重复删除返回“不存在”。
    ///
    /// 不等进行中的刷出：丢弃缓冲、标记为已删除后立刻返回；进行中的刷出在提交时
    /// 发现 blob 已不存在而放弃，它写下的 object 由登记到期后回收。
    pub fn delete(&self, id: BlobId) -> Result<(), DataError> {
        let blob = self.blob(id)?;
        {
            let mut st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            st.deleted = true;
            st.dirty.clear();
            st.flushing = None;
            self.account(&mut st);
        }
        let now = self.clock.now();
        let grace = self.options.gc_grace;
        let result = self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let candidates = object_ids(&tx, id)?;
            tx.execute(
                "DELETE FROM slices WHERE blob_id=?1",
                params![id.0.as_slice()],
            )?;
            tx.execute(
                "DELETE FROM tile_state WHERE blob_id=?1",
                params![id.0.as_slice()],
            )?;
            tx.execute(
                "DELETE FROM blobs WHERE blob_id=?1",
                params![id.0.as_slice()],
            )?;
            release_unreferenced(&tx, &candidates, ts(now.plus(grace)))?;
            tx.commit()?;
            Ok(())
        });
        // 无论成败都丢掉内存状态：成功则 blob 不复存在，失败则下次访问从元数据库重新加载
        // （没刷出的写入丢失）。
        self.blobs.lock().unwrap().remove(&id);
        result
    }

    // ---- 读写 ----

    pub fn length(&self, id: BlobId) -> Result<u64, DataError> {
        let blob = self.blob(id)?;
        let st = blob.state.lock().unwrap();
        if st.deleted {
            return Err(DataError::BlobNotFound);
        }
        Ok(st.length)
    }

    pub fn write_at(&self, id: BlobId, offset: u64, data: &[u8]) -> Result<(), DataError> {
        self.admit(id)?;
        {
            let blob = self.blob(id)?;
            let mut st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            st.dirty.write(offset, data);
            st.length = st.length.max(offset + data.len() as u64);
            self.account(&mut st);
        }
        self.relieve(id)
    }

    /// 当前所有 blob 里还没提交的数据总字节数。
    pub fn dirty_bytes(&self) -> u64 {
        *self.dirty_total.lock().unwrap()
    }

    /// 把这个 blob 当前的未提交字节数记进全局总量。调用时持有它的状态锁。
    fn account(&self, st: &mut BlobState) {
        let now = st.dirty.bytes() + st.flushing.as_ref().map_or(0, |f| f.bytes());
        let mut total = self.dirty_total.lock().unwrap();
        *total = *total - st.accounted + now;
        let shrank = now < st.accounted;
        st.accounted = now;
        drop(total);
        if shrank {
            self.dirty_drained.notify_all();
        }
    }

    /// 写入之前：这个 blob 的脏缓冲已经超过硬上限（软上限的两倍）说明刷出一直没成功，
    /// 再试一次，仍然超限就拒绝写入，避免内存无限增长。
    fn admit(&self, id: BlobId) -> Result<(), DataError> {
        let hard = self.options.max_dirty_per_blob.saturating_mul(2);
        let over = |b: &Blob| b.state.lock().unwrap().dirty.bytes() >= hard;
        let blob = self.blob(id)?;
        if over(&blob) {
            let _ = self.flush(id);
            if over(&blob) {
                return Err(DataError::BufferFull);
            }
        }
        Ok(())
    }

    /// 写入之后：这个 blob 的缓冲达到软上限就刷出；全局总量超限就先刷出最大的缓冲，
    /// 还不够就等其他线程的刷出完成。刷出失败不让这次写入失败（数据还在缓冲里），
    /// 由 `admit` 在缓冲继续增长到硬上限时拒绝。
    fn relieve(&self, id: BlobId) -> Result<(), DataError> {
        let blob = self.blob(id)?;
        if blob.state.lock().unwrap().dirty.bytes() >= self.options.max_dirty_per_blob {
            let _ = self.flush(id);
        }
        let limit = self.options.max_dirty_total;
        let mut flush_failed = false;
        for _ in 0..8 {
            if self.dirty_bytes() <= limit {
                return Ok(());
            }
            match self.largest_dirty() {
                Some(big) => {
                    if self.flush(big).is_err() {
                        flush_failed = true;
                        break;
                    }
                }
                None => break,
            }
        }
        let mut total = self.dirty_total.lock().unwrap();
        // 刷出失败时等也没有用，不拖慢写入；否则剩下的是别的线程正在刷出的数据，等它们提交。
        if !flush_failed {
            total = self
                .dirty_drained
                .wait_timeout_while(total, Duration::from_secs(5), |t| *t > limit)
                .unwrap()
                .0;
        }
        if *total > limit.saturating_mul(2) {
            return Err(DataError::BufferFull);
        }
        Ok(())
    }

    /// 脏缓冲（不含刷出中的）最大的 blob。
    fn largest_dirty(&self) -> Option<BlobId> {
        let all: Vec<(BlobId, Arc<Blob>)> = self
            .blobs
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        all.into_iter()
            .map(|(id, b)| (b.state.lock().unwrap().dirty.bytes(), id))
            .filter(|(n, _)| *n > 0)
            .max()
            .map(|(_, id)| id)
    }

    /// 读 `[offset, offset+len)`，超出 blob 长度的部分不返回；起点不小于长度时返回空。
    ///
    /// 先在锁内取得一个一致的视图（slice 列表和缓冲里相关部分的拷贝），再释放锁去读
    /// object，所以读不会挡住写，也不会挡住刷出。
    pub fn read_at(&self, id: BlobId, offset: u64, len: u64) -> Result<Vec<u8>, DataError> {
        let blob = self.blob(id)?;
        let (end, slices, flushing, dirty) = {
            let st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            if offset >= st.length || len == 0 {
                return Ok(Vec::new());
            }
            let end = st.length.min(offset.saturating_add(len));
            let slices = self.load_slices(id, offset, end)?;
            let flushing = st.flushing.as_ref().map(|f| f.clip(offset, end));
            (end, slices, flushing, st.dirty.clip(offset, end))
        };
        let mut out = vec![0u8; (end - offset) as usize];
        let spans: Vec<SliceSpan> = slices.iter().map(SliceRow::span).collect();
        let mut fetched: HashMap<ObjectId, Vec<u8>> = HashMap::new();
        for seg in resolve(&spans, offset, end) {
            let s = &slices[seg.slice];
            let data = match fetched.entry(s.object_id) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => e.insert(self.fetch_object(s)?),
            };
            let from = seg.object_offset as usize;
            let to = from + seg.len as usize;
            let dst = (seg.start - offset) as usize;
            out[dst..dst + seg.len as usize].copy_from_slice(&data[from..to]);
        }
        // 读到的 object 如果在读缓存要求的位置上还没有副本，排队建缓存（不阻塞这次读）。
        self.queue_read_cache(id, &slices);
        // 刷出中缓冲在下，脏缓冲在上。
        if let Some(f) = flushing {
            f.overlay(offset, &mut out);
        }
        dirty.overlay(offset, &mut out);
        Ok(out)
    }

    /// 缩小：丢弃超出的数据；扩大：只增加长度，新增部分读为零。
    /// 要等进行中的刷出提交之后才执行。
    pub fn truncate(&self, id: BlobId, new_len: u64) -> Result<(), DataError> {
        let blob = self.blob(id)?;
        let _gate = blob.gate.lock().unwrap();
        // 元数据库的修改和内存状态的修改在同一段持锁区间里完成，
        // 读者取视图时要么看到修改前，要么看到修改后。
        let mut st = blob.state.lock().unwrap();
        if st.deleted {
            return Err(DataError::BlobNotFound);
        }
        let now = self.clock.now();
        let grace = self.options.gc_grace;
        let tile_size = self.tile_size;
        self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            let cut: Vec<(i64, ObjectId, u64, u64)> = {
                let mut stmt = tx.prepare(
                    "SELECT rowid, object_id, blob_offset, length FROM slices
                     WHERE blob_id=?1 AND blob_offset + length > ?2",
                )?;
                let rows = stmt.query_map(params![id.0.as_slice(), new_len as i64], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                let mut v = Vec::new();
                for row in rows {
                    let (rowid, oid, off, len) = row?;
                    v.push((rowid, ObjectId(to16(oid)?), off as u64, len as u64));
                }
                v
            };
            let mut candidates = Vec::new();
            let mut touched = BTreeSet::new();
            for (rowid, oid, off, _len) in cut {
                if off >= new_len {
                    tx.execute("DELETE FROM slices WHERE rowid=?1", params![rowid])?;
                } else {
                    tx.execute(
                        "UPDATE slices SET length=?1 WHERE rowid=?2",
                        params![(new_len - off) as i64, rowid],
                    )?;
                }
                touched.insert(off / tile_size);
                bump_tile(&tx, id, off / tile_size, ts(now))?;
                candidates.push(oid);
            }
            for tile in touched {
                recompute_live_bytes(&tx, id, tile, tile_size)?;
            }
            tx.execute(
                "UPDATE blobs SET length=?1 WHERE blob_id=?2",
                params![new_len as i64, id.0.as_slice()],
            )?;
            release_unreferenced(&tx, &candidates, ts(now.plus(grace)))?;
            tx.commit()?;
            Ok(())
        })?;
        st.dirty.truncate(new_len);
        st.length = new_len;
        self.account(&mut st);
        Ok(())
    }

    /// 把缓冲里的写入落到存储位置，并在一个事务里切换元数据。
    ///
    /// 同一个 blob 的刷出串行执行。物理写入期间不持有 blob 的状态锁，新的写入进入新的
    /// 脏缓冲。失败时数据退回脏缓冲（在新写入之下），可以重试；已经写入存储位置的
    /// object 由待删除表里的登记兜底回收。
    pub fn flush(&self, id: BlobId) -> Result<(), DataError> {
        self.flush_with(id, None).map(|_| ())
    }

    /// 同 [`flush`](Self::flush)，并让 `extra` 与切换元数据在同一次提交里执行，省一次落盘。
    /// 没有要刷出的数据时 `extra` 单独在一个事务里执行。返回 `extra` 是否已执行。
    pub fn flush_with(&self, id: BlobId, extra: Option<&CommitHook>) -> Result<bool, DataError> {
        let blob = self.blob(id)?;
        let _gate = blob.gate.lock().unwrap();
        let (taken, length) = {
            let mut st = blob.state.lock().unwrap();
            if st.deleted {
                return Err(DataError::BlobNotFound);
            }
            if st.dirty.is_empty() {
                drop(st);
                if let Some(f) = extra {
                    self.meta.with(|c| {
                        let tx = c.transaction()?;
                        f(&tx)?;
                        tx.commit()?;
                        Ok(())
                    })?;
                    return Ok(true);
                }
                return Ok(false);
            }
            let taken = Arc::new(std::mem::take(&mut st.dirty));
            st.flushing = Some(taken.clone());
            (taken, st.length)
        };
        match self.flush_taken(id, &taken, length, extra) {
            Ok(touched) => {
                {
                    let mut st = blob.state.lock().unwrap();
                    st.flushing = None;
                    self.account(&mut st);
                }
                // 刷出之后 slice 堆积的 tile 马上整理（这是刷出串行位置里的同步整理）；
                // 整理失败不影响这次刷出，留给之后的维护。
                for tile in touched {
                    let _ = self.compact_tile(id, tile, false);
                }
                Ok(extra.is_some())
            }
            Err(e) => {
                let mut st = blob.state.lock().unwrap();
                st.flushing = None;
                if !st.deleted {
                    // 退回：刷出的数据在下，期间新写的在上。
                    let mut merged = (*taken).clone();
                    for (start, data) in st.dirty.iter() {
                        merged.write(start, data);
                    }
                    st.dirty = merged;
                }
                self.account(&mut st);
                Err(e)
            }
        }
    }

    /// 写出 object 并提交，返回被改动的 tile。
    fn flush_taken(
        &self,
        id: BlobId,
        taken: &Extents,
        length: u64,
        extra: Option<&CommitHook>,
    ) -> Result<BTreeSet<u64>, DataError> {
        let mut uploaded = Vec::new();
        for (start, data) in taken.iter() {
            for (chunk_start, chunk) in self.split(start, data) {
                uploaded.push(self.upload(id, chunk_start, chunk)?);
            }
        }
        let now = self.clock.now();
        let tile_size = self.tile_size;
        let mut touched = BTreeSet::new();
        self.meta.with(|c| {
            let tx = c.transaction()?;
            require_blob(&tx, id)?;
            for u in &uploaded {
                let size = u.len as i64;
                commit_object(&tx, u)?;
                let tile = u.blob_offset / tile_size;
                let seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq), 0) + 1 FROM slices WHERE blob_id=?1 AND tile_idx=?2",
                    params![id.0.as_slice(), tile as i64],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "INSERT INTO slices(blob_id, tile_idx, blob_offset, length, object_id, object_offset, seq)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
                    params![
                        id.0.as_slice(),
                        tile as i64,
                        u.blob_offset as i64,
                        size,
                        u.object_id.0.as_slice(),
                        seq
                    ],
                )?;
                bump_tile(&tx, id, tile, ts(now))?;
                touched.insert(tile);
            }
            for tile in &touched {
                recompute_live_bytes(&tx, id, *tile, tile_size)?;
            }
            tx.execute(
                "UPDATE blobs SET length=?1 WHERE blob_id=?2",
                params![length as i64, id.0.as_slice()],
            )?;
            if let Some(f) = extra {
                f(&tx)?;
            }
            tx.commit()?;
            Ok(())
        })?;
        Ok(touched)
    }

    // ---- 回收 ----

    /// 物理删除待删除表里已到期的 object，返回删除的个数。
    /// 先认领再删除；删除失败则保留已认领的记录，下次继续。
    pub fn reclaim(&self) -> Result<usize, DataError> {
        let now = ts(self.clock.now());
        let due: Vec<(ObjectId, LocationId)> = self.meta.with(|c| {
            let mut stmt =
                c.prepare("SELECT object_id, location_id FROM gc_queue WHERE due_at <= ?1")?;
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
        let mut removed = 0;
        for (oid, loc) in due {
            let Some(store) = self.store(loc) else {
                continue;
            };
            self.meta.with(|c| {
                c.execute(
                    "UPDATE gc_queue SET claimed=1 WHERE object_id=?1 AND location_id=?2",
                    params![oid.0.as_slice(), loc.0.as_slice()],
                )?;
                Ok(())
            })?;
            match store.delete(oid) {
                Ok(()) | Err(StorageError::NotFound) => {}
                Err(_) => continue,
            }
            self.meta.with(|c| {
                c.execute(
                    "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2",
                    params![oid.0.as_slice(), loc.0.as_slice()],
                )?;
                Ok(())
            })?;
            removed += 1;
        }
        Ok(removed)
    }

    // ---- 内部 ----

    fn store(&self, loc: LocationId) -> Option<Arc<dyn ObjectStore>> {
        self.stores
            .read()
            .unwrap()
            .iter()
            .find(|(id, _)| *id == loc)
            .map(|(_, s)| s.clone())
    }

    /// 不再使用一个存储位置。进行中的读写已经拿到的句柄不受影响。
    pub fn detach(&self, id: LocationId) {
        self.stores.write().unwrap().retain(|(i, _)| *i != id);
    }

    /// 运行中接入一个新的存储位置。已经接入的位置不能重复接入。
    pub fn attach(&self, id: LocationId, store: Arc<dyn ObjectStore>) -> bool {
        let mut stores = self.stores.write().unwrap();
        if stores.iter().any(|(i, _)| *i == id) {
            return false;
        }
        stores.push((id, store));
        true
    }

    /// 取得 blob 的内存状态，没有则从元数据库加载。
    fn blob(&self, id: BlobId) -> Result<Arc<Blob>, DataError> {
        let mut map = self.blobs.lock().unwrap();
        if let Some(b) = map.get(&id) {
            return Ok(b.clone());
        }
        let length: Option<i64> = self.meta.with(|c| {
            Ok(c.query_row(
                "SELECT length FROM blobs WHERE blob_id=?1 AND delete_started_at IS NULL",
                params![id.0.as_slice()],
                |r| r.get(0),
            )
            .optional()?)
        })?;
        let length = length.ok_or(DataError::BlobNotFound)? as u64;
        let b = Arc::new(Blob {
            state: Mutex::new(BlobState {
                length,
                dirty: Extents::default(),
                flushing: None,
                deleted: false,
                accounted: 0,
            }),
            gate: Mutex::new(()),
        });
        map.insert(id, b.clone());
        Ok(b)
    }

    /// 按 tile 边界和 `max_object_size` 切分一段连续的写入。
    fn split<'a>(&self, start: u64, data: &'a [u8]) -> Vec<(u64, &'a [u8])> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            let abs = start + pos as u64;
            let to_tile_end = self.tile_size - abs % self.tile_size;
            let n = to_tile_end
                .min(self.options.max_object_size)
                .min((data.len() - pos) as u64);
            out.push((abs, &data[pos..pos + n as usize]));
            pos += n as usize;
        }
        out
    }

    /// 当前位置视图里已接入（有 store）的位置。
    fn view(&self) -> Vec<LocationInfo> {
        self.view
            .locations()
            .into_iter()
            .filter(|l| self.store(l.id).is_some())
            .collect()
    }

    /// 生成 object id，按策略规划目标位置，对每个目标先登记、再写入。
    ///
    /// 写成功的份数达到写策略要求就算成功，其余的由调和器补齐；达不到则失败，
    /// 已经写下的 object 由登记兜底回收，不会悄悄降低持久性。
    fn upload(&self, blob: BlobId, blob_offset: u64, data: &[u8]) -> Result<Uploaded, DataError> {
        let policy = self.policy.policy_of(blob);
        // 写缓存：先写到写缓存要求指定的位置，这些副本是带有效期的缓存副本，
        // 持久副本之后由调和器补齐。
        let write_cache = match (&policy.write_ack, &policy.write_cache) {
            (WriteAck::CacheDone, Some(spec)) => Some(spec.clone()),
            _ => None,
        };
        let (targets, want, expire_at) = if let Some(spec) = write_cache {
            let only = Policy {
                durable: vec![spec.requirement.clone()],
                write_ack: WriteAck::All,
                read_cache: None,
                write_cache: None,
            };
            let targets = plan(&only, &self.view(), &[]).add;
            let n = targets.len();
            (targets, n, Some(ts(self.clock.now().plus(spec.ttl))))
        } else {
            let targets = plan(&policy, &self.view(), &[]).add;
            let want = match policy.write_ack {
                WriteAck::All | WriteAck::CacheDone => targets.len(),
                WriteAck::AtLeast(k) => k.clamp(1, targets.len().max(1)),
            };
            (targets, want, None)
        };
        if targets.is_empty() {
            return Err(DataError::NoLocation);
        }
        let object_id = ObjectId(random16());
        // 先逐个登记，再并行写：各份副本落盘互不依赖，串行写会让多份副本的耗时相加。
        let now_due = ts(self.clock.now().plus(self.options.lease));
        for loc in &targets {
            self.meta.with(|c| {
                c.execute(
                    "INSERT INTO gc_queue(object_id, location_id, due_at, claimed) VALUES(?1, ?2, ?3, 0)",
                    params![object_id.0.as_slice(), loc.0.as_slice(), now_due],
                )?;
                Ok(())
            })?;
        }
        let results: Vec<(LocationId, Result<(), crate::storage::StorageError>)> =
            if targets.len() == 1 {
                let store = self.store(targets[0]).expect("视图已按 store 过滤");
                vec![(targets[0], store.put(object_id, data))]
            } else {
                std::thread::scope(|sc| {
                    let handles: Vec<_> = targets
                        .iter()
                        .map(|loc| {
                            let store = self.store(*loc).expect("视图已按 store 过滤");
                            let loc = *loc;
                            sc.spawn(move || (loc, store.put(object_id, data)))
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                })
            };
        let mut done = Vec::new();
        let mut last = DataError::NoLocation;
        for (loc, r) in results {
            match r {
                Ok(()) => done.push(loc),
                // 这个位置写不进去。登记留在待删除表里，到期后回收。
                Err(e) => last = DataError::Storage(e),
            }
        }
        if done.len() < want {
            return Err(last);
        }
        Ok(Uploaded {
            blob_offset,
            len: data.len() as u64,
            object_id,
            locations: done,
            checksum: crc32fast::hash(data),
            expire_at,
        })
    }

    fn load_slices(&self, id: BlobId, start: u64, end: u64) -> Result<Vec<SliceRow>, DataError> {
        let first_tile = start / self.tile_size;
        let last_tile = (end - 1) / self.tile_size;
        self.meta.with(|c| {
            let mut stmt = c.prepare(
                "SELECT s.blob_offset, s.length, s.object_offset, s.seq, s.object_id, o.checksum, o.stored_size
                 FROM slices s JOIN objects o ON o.object_id = s.object_id
                 WHERE s.blob_id=?1 AND s.tile_idx BETWEEN ?2 AND ?3
                   AND s.blob_offset < ?5 AND s.blob_offset + s.length > ?4",
            )?;
            let rows = stmt.query_map(
                params![
                    id.0.as_slice(),
                    first_tile as i64,
                    last_tile as i64,
                    start as i64,
                    end as i64
                ],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Vec<u8>>(4)?,
                        r.get::<_, u32>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                },
            )?;
            let mut out = Vec::new();
            for row in rows {
                let (bo, len, oo, seq, oid, checksum, stored) = row?;
                out.push(SliceRow {
                    blob_offset: bo as u64,
                    length: len as u64,
                    object_offset: oo as u64,
                    seq: seq as u64,
                    object_id: ObjectId(to16(oid)?),
                    checksum,
                    stored_size: stored as u64,
                    locations: Vec::new(),
                });
            }
            for row in &mut out {
                row.locations = replica_locations(c, row.object_id)?;
            }
            Ok(out)
        })
    }

    /// 从某个副本取整个 object 并校验。
    ///
    /// 先试读者取视图时记下的副本；都读不到时重新查一次副本表再试：期间调和器可能把
    /// object 搬到了别处并删掉了旧副本。在线的位置排在前面。
    fn fetch_object(&self, s: &SliceRow) -> Result<Vec<u8>, DataError> {
        self.fetch_replica(s.object_id, s.stored_size, s.checksum, s.locations.clone())
    }

    fn fetch_replica(
        &self,
        object_id: ObjectId,
        stored_size: u64,
        checksum: u32,
        mut candidates: Vec<Replica>,
    ) -> Result<Vec<u8>, DataError> {
        let mut tried: BTreeSet<LocationId> = BTreeSet::new();
        let mut corrupt = false;
        for round in 0..2 {
            let online: BTreeSet<LocationId> = self
                .view
                .locations()
                .into_iter()
                .filter(|l| l.available())
                .map(|l| l.id)
                .collect();
            // 在线的优先，其次缓存副本（读缓存副本比持久副本便宜）。
            candidates.sort_by_key(|r| (!online.contains(&r.loc), !r.cache));
            for r in &candidates {
                if !tried.insert(r.loc) {
                    continue;
                }
                let Some(store) = self.store(r.loc) else {
                    continue;
                };
                if let Ok(data) = store.get(object_id) {
                    if data.len() as u64 == stored_size && crc32fast::hash(&data) == checksum {
                        if r.cache {
                            self.touches
                                .lock()
                                .unwrap()
                                .insert((object_id, r.loc), self.clock.now());
                        }
                        return Ok(data);
                    }
                    corrupt = true;
                }
            }
            if round == 0 {
                candidates = self.meta.with(|c| replica_locations(c, object_id))?;
            }
        }
        if corrupt {
            Err(DataError::Corrupt(object_id))
        } else {
            Err(DataError::ObjectUnavailable(object_id))
        }
    }
}

/// 和刷出同一次提交里执行的附加操作。
pub type CommitHook = dyn Fn(&Transaction<'_>) -> Result<(), DataError>;

/// 默认的位置视图：给定的位置全部启用、在线、没有标签。
struct AllOnline(Vec<LocationId>);

impl Locations for AllOnline {
    fn locations(&self) -> Vec<LocationInfo> {
        self.0
            .iter()
            .map(|id| LocationInfo::new(*id, &crate::util::hex(&id.0)))
            .collect()
    }
}

struct Uploaded {
    blob_offset: u64,
    len: u64,
    object_id: ObjectId,
    locations: Vec<LocationId>,
    checksum: u32,
    /// 这些副本是带有效期的缓存副本（写缓存）；`None` 表示持久副本。
    expire_at: Option<i64>,
}

pub(crate) struct SliceRow {
    blob_offset: u64,
    length: u64,
    object_offset: u64,
    seq: u64,
    object_id: ObjectId,
    checksum: u32,
    stored_size: u64,
    /// 取 slice 列表的同一时刻记下的副本位置。读者之后用它读 object，不再查询副本表：
    /// object 被整理替换之后副本记录会立刻删除，但物理文件在宽限期内仍然在。
    locations: Vec<Replica>,
}

impl SliceRow {
    fn span(&self) -> SliceSpan {
        SliceSpan {
            blob_offset: self.blob_offset,
            length: self.length,
            object_offset: self.object_offset,
            seq: self.seq,
        }
    }
}

/// 在提交事务里登记一个新写入的 object：撤销各副本的待删除登记，写入 object 和副本记录。
fn commit_object(tx: &Transaction<'_>, u: &Uploaded) -> Result<(), DataError> {
    for loc in &u.locations {
        let n = tx.execute(
            "DELETE FROM gc_queue WHERE object_id=?1 AND location_id=?2 AND claimed=0",
            params![u.object_id.0.as_slice(), loc.0.as_slice()],
        )?;
        if n == 0 {
            return Err(DataError::RegistrationLost);
        }
    }
    tx.execute(
        "INSERT INTO objects(object_id, size, stored_size, checksum, codec, key_id, live_bytes)
         VALUES(?1, ?2, ?2, ?3, 'none', NULL, ?2)",
        params![u.object_id.0.as_slice(), u.len as i64, u.checksum],
    )?;
    for loc in &u.locations {
        tx.execute(
            "INSERT INTO replicas(object_id, location_id, expire_at) VALUES(?1, ?2, ?3)",
            params![u.object_id.0.as_slice(), loc.0.as_slice(), u.expire_at],
        )?;
    }
    Ok(())
}

fn to16(v: Vec<u8>) -> Result<[u8; 16], DataError> {
    v.try_into()
        .map_err(|_| DataError::Meta("id 长度不是 16 字节".into()))
}

fn require_blob(tx: &Transaction<'_>, id: BlobId) -> Result<(), DataError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM blobs WHERE blob_id=?1 AND delete_started_at IS NULL",
            params![id.0.as_slice()],
            |r| r.get(0),
        )
        .optional()?;
    found.map(|_| ()).ok_or(DataError::BlobNotFound)
}

fn object_ids(tx: &Transaction<'_>, id: BlobId) -> Result<Vec<ObjectId>, DataError> {
    let mut stmt = tx.prepare("SELECT DISTINCT object_id FROM slices WHERE blob_id=?1")?;
    let rows = stmt.query_map(params![id.0.as_slice()], |r| r.get::<_, Vec<u8>>(0))?;
    let mut v = Vec::new();
    for row in rows {
        v.push(ObjectId(to16(row?)?));
    }
    Ok(v)
}

/// 按遮蔽关系重新计算该 tile 里每个 object 仍然可见的字节数。
fn recompute_live_bytes(
    tx: &Transaction<'_>,
    id: BlobId,
    tile: u64,
    tile_size: u64,
) -> Result<(), DataError> {
    let rows = tile_rows(tx, id, tile)?;
    let spans: Vec<SliceSpan> = rows.iter().map(SliceRow::span).collect();
    let mut live: HashMap<ObjectId, u64> = rows.iter().map(|r| (r.object_id, 0)).collect();
    for seg in resolve(&spans, tile * tile_size, (tile + 1) * tile_size) {
        *live.get_mut(&rows[seg.slice].object_id).unwrap() += seg.len;
    }
    for (oid, bytes) in live {
        tx.execute(
            "UPDATE objects SET live_bytes=?1 WHERE object_id=?2",
            params![bytes as i64, oid.0.as_slice()],
        )?;
    }
    Ok(())
}

/// 一个 tile 里的全部 slice，连同所属 object 的校验信息。
fn tile_rows(c: &rusqlite::Connection, id: BlobId, tile: u64) -> Result<Vec<SliceRow>, DataError> {
    let mut stmt = c.prepare(
        "SELECT s.blob_offset, s.length, s.object_offset, s.seq, s.object_id, o.checksum, o.stored_size
         FROM slices s JOIN objects o ON o.object_id = s.object_id
         WHERE s.blob_id=?1 AND s.tile_idx=?2",
    )?;
    let rows = stmt.query_map(params![id.0.as_slice(), tile as i64], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Vec<u8>>(4)?,
            r.get::<_, u32>(5)?,
            r.get::<_, i64>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (bo, len, oo, seq, oid, checksum, stored) = row?;
        out.push(SliceRow {
            blob_offset: bo as u64,
            length: len as u64,
            object_offset: oo as u64,
            seq: seq as u64,
            object_id: ObjectId(to16(oid)?),
            checksum,
            stored_size: stored as u64,
            locations: Vec::new(),
        });
    }
    for row in &mut out {
        row.locations = replica_locations(c, row.object_id)?;
    }
    Ok(out)
}

/// 一份副本：所在位置，以及它现在是不是带有效期的缓存副本。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Replica {
    pub loc: LocationId,
    pub cache: bool,
}

fn replica_locations(
    c: &rusqlite::Connection,
    object: ObjectId,
) -> Result<Vec<Replica>, DataError> {
    let mut stmt = c.prepare("SELECT location_id, expire_at FROM replicas WHERE object_id=?1")?;
    let rows = stmt.query_map(params![object.0.as_slice()], |r| {
        Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Option<i64>>(1)?))
    })?;
    let mut v = Vec::new();
    for row in rows {
        let (loc, exp) = row?;
        v.push(Replica {
            loc: LocationId(to16(loc)?),
            cache: exp.is_some(),
        });
    }
    Ok(v)
}

/// 记录该 tile 被改动：版本加一，更新最后写入时间。
fn bump_tile(tx: &Transaction<'_>, id: BlobId, tile: u64, now: i64) -> Result<(), DataError> {
    tx.execute(
        "INSERT INTO tile_state(blob_id, tile_idx, version, last_write) VALUES(?1, ?2, 1, ?3)
         ON CONFLICT(blob_id, tile_idx) DO UPDATE SET version = version + 1, last_write = ?3",
        params![id.0.as_slice(), tile as i64, now],
    )?;
    Ok(())
}

/// 对不再被任何 slice 引用的 object：把它的副本登记到待删除表，并删除 object 和副本记录。
fn release_unreferenced(
    tx: &Transaction<'_>,
    candidates: &[ObjectId],
    due_at: i64,
) -> Result<(), DataError> {
    for oid in candidates {
        let referenced: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM slices WHERE object_id=?1 LIMIT 1",
                params![oid.0.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        if referenced.is_some() {
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO gc_queue(object_id, location_id, due_at, claimed)
             SELECT object_id, location_id, ?2, 0 FROM replicas WHERE object_id=?1",
            params![oid.0.as_slice(), due_at],
        )?;
        tx.execute(
            "DELETE FROM replicas WHERE object_id=?1",
            params![oid.0.as_slice()],
        )?;
        tx.execute(
            "DELETE FROM objects WHERE object_id=?1",
            params![oid.0.as_slice()],
        )?;
    }
    Ok(())
}
