//! 内存驱动：object 存在内存里。
//!
//! 它既是第一个驱动，也是测试替身：可以让整个位置离线、变成只读、限制容量，
//! 让指定的调用失败，或者给每次调用加上延迟。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, ObjectId, ObjectStore, Stat,
    StorageError,
};

/// 可以被注入故障的调用。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    Put,
    Get,
    Delete,
    Stat,
    Identity,
    Init,
}

const MIB: u64 = 1024 * 1024;

fn default_limits() -> Limits {
    Limits {
        min: 0,
        max: 64 * MIB,
        preferred: 8 * MIB,
    }
}

#[derive(Default)]
struct State {
    objects: HashMap<ObjectId, Vec<u8>>,
    used: u64,
    capacity: Option<u64>,
    identity: Option<LocationId>,
    offline: bool,
    read_only: bool,
    delay: Duration,
    failures: HashMap<Op, VecDeque<StorageError>>,
}

/// 一块“盘”的内容。同一块盘可以被关闭后重新打开，数据还在。
#[derive(Default)]
struct Disk {
    state: Mutex<State>,
}

impl Disk {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

/// 控制一块内存盘的行为，供测试使用。
#[derive(Clone)]
pub struct Control {
    disk: Arc<Disk>,
}

impl Control {
    /// 让整块盘离线：所有调用返回“不可用”。数据保留。
    pub fn set_offline(&self, offline: bool) {
        self.disk.lock().offline = offline;
    }

    /// 让整块盘变成只读：写入类调用返回“只读”。
    pub fn set_read_only(&self, read_only: bool) {
        self.disk.lock().read_only = read_only;
    }

    /// 给每次调用增加固定延迟。
    pub fn set_delay(&self, delay: Duration) {
        self.disk.lock().delay = delay;
    }

    /// 让接下来对 `op` 的 `times` 次调用依次返回 `error`，之后恢复正常。
    pub fn fail_next(&self, op: Op, error: StorageError, times: usize) {
        let mut st = self.disk.lock();
        let queue = st.failures.entry(op).or_default();
        for _ in 0..times {
            queue.push_back(error.clone());
        }
    }

    /// 取消所有尚未用掉的注入故障。
    pub fn clear_failures(&self) {
        self.disk.lock().failures.clear();
    }

    pub fn object_ids(&self) -> Vec<ObjectId> {
        let mut ids: Vec<_> = self.disk.lock().objects.keys().copied().collect();
        ids.sort();
        ids
    }

    pub fn object_count(&self) -> usize {
        self.disk.lock().objects.len()
    }

    pub fn contains(&self, id: ObjectId) -> bool {
        self.disk.lock().objects.contains_key(&id)
    }

    /// 直接改写一个已有 object 的内容，用来模拟位置里的文件损坏。
    pub fn overwrite_directly(&self, id: ObjectId, data: Vec<u8>) {
        let mut st = self.disk.lock();
        if let Some(old) = st.objects.insert(id, data.clone()) {
            st.used = st.used - old.len() as u64 + data.len() as u64;
        }
    }

    /// 直接取走一个 object，不经过接口，用来模拟位置里的文件被手工删掉。
    pub fn remove_directly(&self, id: ObjectId) -> bool {
        let mut st = self.disk.lock();
        match st.objects.remove(&id) {
            Some(data) => {
                st.used -= data.len() as u64;
                true
            }
            None => false,
        }
    }
}

/// 内存驱动。配置项：
/// - `name`（必填）：盘的名字，同名的实例打开的是同一块盘；
/// - `capacity`（可选）：容量字节数，不填则容量未知、不限制。
#[derive(Default)]
pub struct MemoryDriver {
    disks: Mutex<HashMap<String, Arc<Disk>>>,
}

impl MemoryDriver {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取得已打开过的盘的控制句柄。
    pub fn control(&self, name: &str) -> Option<Control> {
        self.disks
            .lock()
            .unwrap()
            .get(name)
            .map(|d| Control { disk: d.clone() })
    }

    fn parse(config: &Config) -> Result<(String, Option<u64>), String> {
        let name = config
            .get("name")
            .filter(|n| !n.is_empty())
            .ok_or("缺少配置项 name")?;
        let capacity = match config.get("capacity") {
            None => None,
            Some(c) => Some(
                c.parse::<u64>()
                    .map_err(|_| format!("capacity 不是整数：{c}"))?,
            ),
        };
        Ok((name.to_string(), capacity))
    }
}

impl Driver for MemoryDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "memory".into(),
            description: "把 object 存在内存里，用于测试".into(),
            default_limits: default_limits(),
            capabilities: Capabilities::default(),
        }
    }

    fn check(&self, config: &Config) -> Result<(), String> {
        Self::parse(config).map(|_| ())
    }

    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let (name, capacity) = Self::parse(config).map_err(StorageError::NeedsAttention)?;
        let disk = self.disks.lock().unwrap().entry(name).or_default().clone();
        {
            let mut st = disk.lock();
            if st.capacity.is_none() {
                st.capacity = capacity;
            }
        }
        Ok(Box::new(MemoryStore::on(disk)))
    }
}

/// 内存驱动的实例。
pub struct MemoryStore {
    disk: Arc<Disk>,
    closed: AtomicBool,
}

impl MemoryStore {
    /// 创建一个独立的内存盘及其控制句柄，不经过驱动。
    pub fn standalone(capacity: Option<u64>) -> (Self, Control) {
        let disk = Arc::new(Disk::default());
        disk.lock().capacity = capacity;
        (Self::on(disk.clone()), Control { disk })
    }

    fn on(disk: Arc<Disk>) -> Self {
        Self {
            disk,
            closed: AtomicBool::new(false),
        }
    }

    /// 每次调用的公共前置：延迟、是否已关闭、是否离线、是否有注入的故障。
    fn enter(&self, op: Op) -> Result<MutexGuard<'_, State>, StorageError> {
        let delay = self.disk.lock().delay;
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(StorageError::Unavailable);
        }
        let mut st = self.disk.lock();
        if st.offline {
            return Err(StorageError::Unavailable);
        }
        if let Some(err) = st.failures.get_mut(&op).and_then(VecDeque::pop_front) {
            return Err(err);
        }
        Ok(st)
    }
}

impl ObjectStore for MemoryStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        let mut st = self.enter(Op::Put)?;
        if st.read_only {
            return Err(StorageError::ReadOnly);
        }
        if st.objects.contains_key(&id) {
            return Err(StorageError::AlreadyExists);
        }
        let len = data.len() as u64;
        if st.capacity.is_some_and(|cap| st.used + len > cap) {
            return Err(StorageError::NoSpace);
        }
        st.objects.insert(id, data.to_vec());
        st.used += len;
        Ok(())
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        let st = self.enter(Op::Get)?;
        st.objects.get(&id).cloned().ok_or(StorageError::NotFound)
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        let mut st = self.enter(Op::Delete)?;
        if st.read_only {
            return Err(StorageError::ReadOnly);
        }
        match st.objects.remove(&id) {
            Some(data) => {
                st.used -= data.len() as u64;
                Ok(())
            }
            None => Err(StorageError::NotFound),
        }
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        let st = self.enter(Op::Stat)?;
        Ok(match st.capacity {
            Some(cap) => Stat {
                total: Some(cap),
                free: Some(cap.saturating_sub(st.used)),
            },
            None => Stat::default(),
        })
    }

    fn limits(&self) -> Limits {
        default_limits()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        Ok(self.enter(Op::Identity)?.identity)
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        let mut st = self.enter(Op::Init)?;
        if st.read_only {
            return Err(StorageError::ReadOnly);
        }
        if st.identity.is_some() {
            return Err(StorageError::AlreadyExists);
        }
        st.identity = Some(id);
        Ok(())
    }

    fn close(&self) -> Result<(), StorageError> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    #[test]
    fn put_get_delete_round_trip() {
        let (s, c) = MemoryStore::standalone(None);
        s.put(oid(1), b"hello").unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"hello");
        assert!(c.contains(oid(1)));
        s.delete(oid(1)).unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::NotFound));
        assert_eq!(c.object_count(), 0);
    }

    #[test]
    fn put_is_create_only() {
        let (s, _) = MemoryStore::standalone(None);
        s.put(oid(1), b"a").unwrap();
        assert_eq!(s.put(oid(1), b"b"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"a");
    }

    #[test]
    fn missing_object_is_reported_distinctly() {
        let (s, _) = MemoryStore::standalone(None);
        assert_eq!(s.get(oid(9)), Err(StorageError::NotFound));
        assert_eq!(s.delete(oid(9)), Err(StorageError::NotFound));
    }

    #[test]
    fn empty_object_is_allowed() {
        let (s, _) = MemoryStore::standalone(None);
        s.put(oid(1), b"").unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"");
    }

    #[test]
    fn capacity_is_enforced_and_freed_on_delete() {
        let (s, _) = MemoryStore::standalone(Some(10));
        s.put(oid(1), &[0; 6]).unwrap();
        assert_eq!(s.put(oid(2), &[0; 5]), Err(StorageError::NoSpace));
        assert_eq!(
            s.stat().unwrap(),
            Stat {
                total: Some(10),
                free: Some(4)
            }
        );
        s.delete(oid(1)).unwrap();
        s.put(oid(2), &[0; 5]).unwrap();
    }

    #[test]
    fn stat_is_unknown_without_capacity() {
        let (s, _) = MemoryStore::standalone(None);
        assert_eq!(
            s.stat().unwrap(),
            Stat {
                total: None,
                free: None
            }
        );
    }

    #[test]
    fn offline_blocks_every_call_but_keeps_data() {
        let (s, c) = MemoryStore::standalone(None);
        s.put(oid(1), b"x").unwrap();
        c.set_offline(true);
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(2), b"y"), Err(StorageError::Unavailable));
        assert_eq!(s.stat(), Err(StorageError::Unavailable));
        assert_eq!(s.identity(), Err(StorageError::Unavailable));
        c.set_offline(false);
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
    }

    #[test]
    fn read_only_allows_reads_only() {
        let (s, c) = MemoryStore::standalone(None);
        s.put(oid(1), b"x").unwrap();
        c.set_read_only(true);
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
        assert_eq!(s.put(oid(2), b"y"), Err(StorageError::ReadOnly));
        assert_eq!(s.delete(oid(1)), Err(StorageError::ReadOnly));
        assert_eq!(s.init(lid(1)), Err(StorageError::ReadOnly));
    }

    #[test]
    fn injected_failures_are_consumed_in_order() {
        let (s, c) = MemoryStore::standalone(None);
        c.fail_next(Op::Put, StorageError::Transient("网络抖动".into()), 2);
        assert!(matches!(
            s.put(oid(1), b"x"),
            Err(StorageError::Transient(_))
        ));
        assert!(matches!(
            s.put(oid(1), b"x"),
            Err(StorageError::Transient(_))
        ));
        s.put(oid(1), b"x").unwrap();
        // 注入的故障只影响指定的调用。
        c.fail_next(Op::Get, StorageError::NeedsAttention("登录过期".into()), 1);
        s.put(oid(2), b"y").unwrap();
        assert!(matches!(
            s.get(oid(2)),
            Err(StorageError::NeedsAttention(_))
        ));
        assert_eq!(s.get(oid(2)).unwrap(), b"y");
    }

    #[test]
    fn a_failed_put_leaves_nothing_behind() {
        let (s, c) = MemoryStore::standalone(Some(4));
        c.fail_next(Op::Put, StorageError::Transient("x".into()), 1);
        let _ = s.put(oid(1), b"ab");
        assert_eq!(s.put(oid(2), &[0; 10]), Err(StorageError::NoSpace));
        assert_eq!(c.object_count(), 0);
        assert_eq!(s.stat().unwrap().free, Some(4));
    }

    #[test]
    fn identity_can_be_written_once() {
        let (s, _) = MemoryStore::standalone(None);
        assert_eq!(s.identity().unwrap(), None);
        s.init(lid(7)).unwrap();
        assert_eq!(s.identity().unwrap(), Some(lid(7)));
        assert_eq!(s.init(lid(8)), Err(StorageError::AlreadyExists));
        assert_eq!(s.identity().unwrap(), Some(lid(7)));
    }

    #[test]
    fn closed_store_is_unavailable() {
        let (s, _) = MemoryStore::standalone(None);
        s.close().unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
    }

    #[test]
    fn delay_slows_calls() {
        let (s, c) = MemoryStore::standalone(None);
        c.set_delay(Duration::from_millis(30));
        let start = std::time::Instant::now();
        s.put(oid(1), b"x").unwrap();
        assert!(start.elapsed() >= Duration::from_millis(30));
    }

    #[test]
    fn concurrent_puts_of_one_id_have_one_winner() {
        let (s, c) = MemoryStore::standalone(None);
        let s = Arc::new(s);
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || s.put(oid(1), &[i as u8]))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert!(
            results
                .iter()
                .filter(|r| r.is_err())
                .all(|r| *r == Err(StorageError::AlreadyExists))
        );
        assert_eq!(c.object_count(), 1);
    }

    #[test]
    fn driver_checks_config() {
        let d = MemoryDriver::new();
        assert!(d.check(&Config::new()).is_err());
        assert!(d.check(&Config::new().with("name", "a")).is_ok());
        assert!(
            d.check(&Config::new().with("name", "a").with("capacity", "x"))
                .is_err()
        );
        assert!(
            d.check(&Config::new().with("name", "a").with("capacity", "100"))
                .is_ok()
        );
    }

    #[test]
    fn instances_with_the_same_name_share_one_disk() {
        let d = MemoryDriver::new();
        let cfg = Config::new().with("name", "disk1");
        let first = d.open(&cfg).unwrap();
        first.put(oid(1), b"x").unwrap();
        first.close().unwrap();
        let second = d.open(&cfg).unwrap();
        assert_eq!(second.get(oid(1)).unwrap(), b"x");
        let other = d.open(&Config::new().with("name", "disk2")).unwrap();
        assert_eq!(other.get(oid(1)), Err(StorageError::NotFound));
        d.control("disk1").unwrap().set_offline(true);
        assert_eq!(second.get(oid(1)), Err(StorageError::Unavailable));
    }

    proptest::proptest! {
        #[test]
        fn matches_the_reference_model(actions in crate::testkit::object_store::actions_strategy()) {
            let (store, _) = MemoryStore::standalone(None);
            crate::testkit::object_store::run_actions(&store, &actions)
                .map_err(proptest::test_runner::TestCaseError::fail)?;
        }
    }

    #[test]
    fn driver_reports_its_info() {
        let info = MemoryDriver::new().info();
        assert_eq!(info.name, "memory");
        assert_eq!(info.capabilities, Capabilities::default());
    }
}
