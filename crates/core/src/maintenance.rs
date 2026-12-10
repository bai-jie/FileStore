//! 后台维护线程：探测位置状态、位置状态变化时立即调和、定期调和和回收。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::data::DataLayer;
use crate::placement::{Intent, Locations, Observed};
use crate::storage::LocationId;
use crate::storage::managed::ManagedStore;

#[derive(Clone, Debug)]
pub struct MaintenanceOptions {
    /// 检查位置状态变化的间隔；离线的位置在这里被探测。
    pub probe_every: Duration,
    /// 没有状态变化时，定期全量调和的间隔。
    pub reconcile_every: Duration,
    /// 回收的间隔。
    pub reclaim_every: Duration,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        // 初值，未实测。
        Self {
            probe_every: Duration::from_secs(5),
            reconcile_every: Duration::from_secs(300),
            reclaim_every: Duration::from_secs(60),
        }
    }
}

/// 一次后台任务的结果，交给调用方记录。
#[derive(Clone, Debug)]
pub enum Event {
    /// 位置状态发生变化，将立即调和。
    ViewChanged,
    Reconciled(crate::data::ReconcileReport),
    Reclaimed(usize),
    /// 淘汰了这么多份过期的缓存副本。
    Evicted(usize),
    Failed(String),
}

pub struct Maintainer {
    stop: Arc<(Mutex<bool>, Condvar)>,
    done: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

type Signature = Vec<(LocationId, Observed, Intent, Vec<(String, String)>)>;

fn signature(view: &dyn Locations) -> Signature {
    let mut v: Signature = view
        .locations()
        .into_iter()
        .map(|l| (l.id, l.observed, l.intent, l.tags.into_iter().collect()))
        .collect();
    v.sort_by_key(|x| x.0);
    v
}

impl Maintainer {
    pub fn start(
        layer: Arc<DataLayer>,
        stores: impl Fn() -> Vec<Arc<ManagedStore>> + Send + 'static,
        view: Arc<dyn Locations>,
        opts: MaintenanceOptions,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let done = Arc::new(AtomicBool::new(false));
        let (stop2, done2) = (stop.clone(), done.clone());
        let handle = std::thread::spawn(move || {
            let mut last_sig = signature(view.as_ref());
            let mut last_reconcile = Instant::now();
            let mut last_reclaim = Instant::now();
            let mut last_evict = Instant::now();
            loop {
                {
                    let (lock, cv) = &*stop2;
                    let guard = lock.lock().unwrap();
                    let (guard, _) = cv
                        .wait_timeout_while(guard, opts.probe_every, |s| !*s)
                        .unwrap();
                    if *guard {
                        break;
                    }
                }
                // 只探测离线的位置；在线的位置靠正常调用发现问题。
                for s in &stores() {
                    if !s.health().online() {
                        s.probe();
                    }
                }
                let sig = signature(view.as_ref());
                let changed = sig != last_sig;
                if changed {
                    last_sig = sig;
                    on_event(Event::ViewChanged);
                }
                if changed || last_reconcile.elapsed() >= opts.reconcile_every {
                    last_reconcile = Instant::now();
                    match layer.reconcile() {
                        Ok(r) => on_event(Event::Reconciled(r)),
                        Err(e) => on_event(Event::Failed(format!("调和：{e}"))),
                    }
                }
                // 读缓存：建排队的缓存副本、给读过的缓存副本续期、淘汰过期的。
                layer.run_cache_jobs(16);
                layer.flush_touches();
                if last_evict.elapsed() >= opts.reclaim_every {
                    last_evict = Instant::now();
                    match layer.evict_expired() {
                        Ok(n) if n > 0 => on_event(Event::Evicted(n)),
                        Ok(_) => {}
                        Err(e) => on_event(Event::Failed(format!("淘汰缓存：{e}"))),
                    }
                }
                if last_reclaim.elapsed() >= opts.reclaim_every {
                    last_reclaim = Instant::now();
                    match layer.reclaim() {
                        Ok(n) => on_event(Event::Reclaimed(n)),
                        Err(e) => on_event(Event::Failed(format!("回收：{e}"))),
                    }
                }
            }
            done2.store(true, Ordering::SeqCst);
        });
        Maintainer {
            stop,
            done,
            handle: Some(handle),
        }
    }

    /// 停止并等线程结束。
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        {
            let (lock, cv) = &*self.stop;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        debug_assert!(self.done.load(Ordering::SeqCst));
    }
}

impl Drop for Maintainer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::SystemClock;
    use crate::data::Options;
    use crate::meta::Meta;
    use crate::placement::{LocationInfo, Policy, Requirement, Selector, WriteAck};
    use crate::storage::ObjectStore;
    use crate::storage::managed::{Health, ManagedOptions};
    use crate::storage::memory::{Control, MemoryStore};

    struct HealthView(Vec<(LocationId, Arc<Health>)>);

    impl Locations for HealthView {
        fn locations(&self) -> Vec<LocationInfo> {
            self.0
                .iter()
                .map(|(id, h)| {
                    let mut l = LocationInfo::new(*id, "x");
                    l.observed = if h.online() {
                        Observed::Online
                    } else {
                        Observed::Offline
                    };
                    l
                })
                .collect()
        }
    }

    type Rig = (
        Arc<DataLayer>,
        Vec<Arc<ManagedStore>>,
        Vec<Control>,
        Arc<HealthView>,
        Arc<Mutex<Policy>>,
    );

    fn setup(n: usize, copies: usize) -> Rig {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init_tile_size(16).unwrap();
        let opts = ManagedOptions {
            fail_threshold: 1,
            retry_after: Duration::from_secs(3600),
            ..Default::default()
        };
        let mut stores: Vec<(LocationId, Arc<dyn ObjectStore>)> = Vec::new();
        let mut managed = Vec::new();
        let mut controls = Vec::new();
        let mut health = Vec::new();
        for i in 0..n {
            let (s, c) = MemoryStore::standalone(None);
            let m = Arc::new(ManagedStore::new(Arc::new(s), opts.clone()));
            let id = LocationId([i as u8 + 1; 16]);
            health.push((id, m.health()));
            stores.push((id, m.clone()));
            managed.push(m);
            controls.push(c);
        }
        let view = Arc::new(HealthView(health));
        let policy = Arc::new(Mutex::new(Policy {
            durable: vec![Requirement::n_of(copies, Selector::any())],
            write_ack: WriteAck::All,
            read_cache: None,
            write_cache: None,
        }));
        struct P(Arc<Mutex<Policy>>);
        impl crate::placement::PolicyProvider for P {
            fn policy_of(&self, _: crate::data::BlobId) -> Policy {
                self.0.lock().unwrap().clone()
            }
        }
        let layer = DataLayer::new(
            meta,
            stores,
            Arc::new(SystemClock),
            Options {
                max_object_size: 6,
                ..Options::default()
            },
        )
        .unwrap()
        .with_policy(Arc::new(P(policy.clone())))
        .with_locations(view.clone());
        (Arc::new(layer), managed, controls, view, policy)
    }

    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "等待超时：{what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_location_coming_back_triggers_reconcile_without_anyone_asking() {
        let (layer, managed, controls, view, policy) = setup(3, 2);
        // 第三个位置先离线：一次失败的调用就把它标成离线。
        controls[2].set_offline(true);
        let _ = managed[2].put(crate::storage::ObjectId([0; 16]), b"x");
        assert!(!managed[2].health().online());
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"0123456789").unwrap();
        layer.flush(id).unwrap();
        // 策略提高到三份：只能放两份，等第三个位置。
        policy.lock().unwrap().durable = vec![Requirement::n_of(3, Selector::any())];

        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let m = Maintainer::start(
            layer.clone(),
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            MaintenanceOptions {
                probe_every: Duration::from_millis(20),
                reconcile_every: Duration::from_secs(3600),
                reclaim_every: Duration::from_secs(3600),
            },
            move |e| log.lock().unwrap().push(e),
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(controls[2].object_count(), 0);
        controls[2].set_offline(false);
        wait_for("第三份副本出现", || controls[2].object_count() > 0);
        m.stop();
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::ViewChanged))
        );
        assert_eq!(layer.read_at(id, 0, 10).unwrap(), b"0123456789");
    }

    #[test]
    fn periodic_reconcile_and_reclaim_run_and_stop_cleanly() {
        let (layer, managed, _controls, view, _policy) = setup(2, 1);
        let id = layer.create().unwrap();
        layer.write_at(id, 0, b"abcdef").unwrap();
        layer.flush(id).unwrap();
        let count = Arc::new(Mutex::new((0, 0)));
        let c = count.clone();
        let m = Maintainer::start(
            layer,
            {
                let m = managed.clone();
                move || m.clone()
            },
            view,
            MaintenanceOptions {
                probe_every: Duration::from_millis(10),
                reconcile_every: Duration::from_millis(30),
                reclaim_every: Duration::from_millis(30),
            },
            move |e| match e {
                Event::Reconciled(_) => c.lock().unwrap().0 += 1,
                Event::Reclaimed(_) => c.lock().unwrap().1 += 1,
                _ => {}
            },
        );
        wait_for("定期任务运行", || {
            let c = count.lock().unwrap();
            c.0 >= 2 && c.1 >= 2
        });
        let t = Instant::now();
        m.stop();
        assert!(t.elapsed() < Duration::from_secs(1), "停止要及时");
    }
}
