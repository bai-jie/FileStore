//! 存储管理：包在驱动实例外面，加上并发限制、健康状态和快速失败。
//!
//! 驱动的调用是阻塞的、没法中途取消，所以不做抢占式超时：调用多久都等它返回，
//! 但连续失败达到阈值后这个位置记为离线，之后的调用立刻失败，不再拖住调用者；
//! 离线期间每隔一段时间放行一次试探，成功就恢复在线。后台的探测也走同一个入口。

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{Capabilities, Limits, LocationId, ObjectId, ObjectStore, Stat, StorageError};

#[derive(Clone, Debug)]
pub struct ManagedOptions {
    /// 同时进行的调用数上限（每个位置各自一份）。
    pub max_concurrent: usize,
    /// 连续失败多少次记为离线。
    pub fail_threshold: u32,
    /// 离线之后，多久放行一次试探。
    pub retry_after: Duration,
}

impl Default for ManagedOptions {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            max_concurrent: 8,
            fail_threshold: 3,
            retry_after: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct HealthState {
    failures: u32,
    offline_since: Option<Instant>,
    last_attempt: Option<Instant>,
    last_error: Option<String>,
    total: Option<u64>,
    free: Option<u64>,
}

/// 一个位置的运行状态，可以在驱动实例之外读取（位置视图、界面）。
#[derive(Default)]
pub struct Health {
    state: Mutex<HealthState>,
}

impl Health {
    pub fn online(&self) -> bool {
        self.state.lock().unwrap().offline_since.is_none()
    }

    /// 离线了多久；在线返回 `None`。
    pub fn offline_for(&self) -> Option<Duration> {
        self.state
            .lock()
            .unwrap()
            .offline_since
            .map(|t| t.elapsed())
    }

    pub fn last_error(&self) -> Option<String> {
        self.state.lock().unwrap().last_error.clone()
    }

    /// 最近一次查到的（总空间，可用空间）。
    pub fn space(&self) -> (Option<u64>, Option<u64>) {
        let s = self.state.lock().unwrap();
        (s.total, s.free)
    }
}

pub struct ManagedStore {
    inner: Arc<dyn ObjectStore>,
    health: Arc<Health>,
    opts: ManagedOptions,
    in_flight: Mutex<usize>,
    freed: Condvar,
}

impl ManagedStore {
    pub fn new(inner: Arc<dyn ObjectStore>, opts: ManagedOptions) -> Self {
        Self {
            inner,
            health: Arc::new(Health::default()),
            opts,
            in_flight: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    pub fn health(&self) -> Arc<Health> {
        self.health.clone()
    }

    /// 后台探测：离线与否都真的调用一次 `stat`，更新状态和空间。
    pub fn probe(&self) {
        let r = self.call(true, |s| s.stat());
        self.remember_space(&r);
    }

    fn call<T>(
        &self,
        force: bool,
        op: impl FnOnce(&dyn ObjectStore) -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        {
            let mut h = self.health.state.lock().unwrap();
            if h.offline_since.is_some() && !force {
                // 离线：只放行间隔够久的试探，其余立刻失败。
                if h.last_attempt
                    .is_some_and(|t| t.elapsed() < self.opts.retry_after)
                {
                    return Err(StorageError::Unavailable);
                }
            }
            h.last_attempt = Some(Instant::now());
        }
        {
            let mut n = self.in_flight.lock().unwrap();
            while *n >= self.opts.max_concurrent.max(1) {
                n = self.freed.wait(n).unwrap();
            }
            *n += 1;
        }
        let result = op(self.inner.as_ref());
        *self.in_flight.lock().unwrap() -= 1;
        self.freed.notify_one();
        self.record(&result);
        result
    }

    fn remember_space(&self, r: &Result<Stat, StorageError>) {
        if let Ok(st) = r {
            let mut h = self.health.state.lock().unwrap();
            h.total = st.total;
            h.free = st.free;
        }
    }

    fn record<T>(&self, result: &Result<T, StorageError>) {
        let mut h = self.health.state.lock().unwrap();
        match result {
            Ok(_) => {
                h.failures = 0;
                h.offline_since = None;
            }
            // 访问不到或临时错误才算健康问题；找不到、已存在这类是正常的业务结果。
            Err(
                e @ (StorageError::Unavailable
                | StorageError::Transient(_)
                | StorageError::NeedsAttention(_)),
            ) => {
                h.failures += 1;
                h.last_error = Some(e.to_string());
                if h.failures >= self.opts.fail_threshold && h.offline_since.is_none() {
                    h.offline_since = Some(Instant::now());
                }
            }
            Err(e @ (StorageError::NoSpace | StorageError::ReadOnly)) => {
                h.last_error = Some(e.to_string());
            }
            Err(_) => {}
        }
    }
}

impl ObjectStore for ManagedStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.call(false, |s| s.put(id, data))
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.call(false, |s| s.get(id))
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.call(false, |s| s.delete(id))
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        let r = self.call(false, |s| s.stat());
        self.remember_space(&r);
        r
    }

    fn limits(&self) -> Limits {
        self.inner.limits()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.inner.identity()
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.inner.init(id)
    }

    fn close(&self) -> Result<(), StorageError> {
        self.inner.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::memory::{MemoryStore, Op};

    fn managed(opts: ManagedOptions) -> (ManagedStore, crate::storage::memory::Control) {
        let (store, control) = MemoryStore::standalone(Some(1000));
        (ManagedStore::new(Arc::new(store), opts), control)
    }

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    #[test]
    fn repeated_failures_mark_it_offline_and_calls_then_fail_fast() {
        let (m, c) = managed(ManagedOptions {
            retry_after: Duration::from_millis(100),
            ..Default::default()
        });
        assert!(m.health().online());
        c.set_offline(true);
        for _ in 0..3 {
            assert_eq!(m.put(oid(1), b"x"), Err(StorageError::Unavailable));
        }
        assert!(!m.health().online());
        assert!(m.health().last_error().is_some());
        // 离线后即使底层很慢，调用也立刻失败。
        c.set_delay(Duration::from_millis(300));
        let t = Instant::now();
        assert_eq!(m.get(oid(1)), Err(StorageError::Unavailable));
        assert!(t.elapsed() < Duration::from_millis(100));
        // 间隔过后放行一次试探；底层恢复则回到在线。
        c.set_delay(Duration::ZERO);
        c.set_offline(false);
        std::thread::sleep(Duration::from_millis(120));
        m.put(oid(1), b"x").unwrap();
        assert!(m.health().online());
        assert_eq!(m.get(oid(1)).unwrap(), b"x");
    }

    #[test]
    fn business_results_do_not_count_as_failures() {
        let (m, _c) = managed(ManagedOptions::default());
        for _ in 0..10 {
            assert_eq!(m.get(oid(9)), Err(StorageError::NotFound));
        }
        m.put(oid(1), b"x").unwrap();
        assert_eq!(m.put(oid(1), b"y"), Err(StorageError::AlreadyExists));
        assert!(m.health().online());
    }

    #[test]
    fn a_success_resets_the_failure_count() {
        let (m, c) = managed(ManagedOptions::default());
        c.fail_next(Op::Put, StorageError::Transient("x".into()), 2);
        assert!(m.put(oid(1), b"x").is_err());
        assert!(m.put(oid(1), b"x").is_err());
        m.put(oid(1), b"x").unwrap();
        c.fail_next(Op::Put, StorageError::Transient("x".into()), 2);
        assert!(m.put(oid(2), b"x").is_err());
        assert!(m.put(oid(2), b"x").is_err());
        assert!(m.health().online(), "失败被成功打断，没有连续达到阈值");
    }

    #[test]
    fn probing_recovers_an_offline_location_and_reports_space() {
        let (m, c) = managed(ManagedOptions {
            retry_after: Duration::from_secs(3600),
            ..Default::default()
        });
        c.set_offline(true);
        for _ in 0..3 {
            let _ = m.put(oid(1), b"x");
        }
        assert!(!m.health().online());
        c.set_offline(false);
        m.probe();
        assert!(m.health().online());
        assert_eq!(m.health().space().0, Some(1000));
    }

    #[test]
    fn concurrency_is_limited_per_location() {
        let (m, c) = managed(ManagedOptions {
            max_concurrent: 2,
            ..Default::default()
        });
        c.set_delay(Duration::from_millis(50));
        let m = Arc::new(m);
        let start = Instant::now();
        let handles: Vec<_> = (0..6u8)
            .map(|i| {
                let m = m.clone();
                std::thread::spawn(move || m.put(oid(i + 1), b"x").unwrap())
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        // 6 个调用、同时最多 2 个、每个 50ms：至少 3 轮。
        assert!(
            start.elapsed() >= Duration::from_millis(140),
            "{:?}",
            start.elapsed()
        );
    }
}
