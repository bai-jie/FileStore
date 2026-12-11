//! 本地目录驱动：把 object 存成一个目录下的文件。
//!
//! 目录布局：
//! ```text
//! <根目录>/
//!   .location                  身份标记，内容是 location_id
//!   .lock                      独占锁文件
//!   incoming/                  写入中、尚未放到最终位置的文件
//!   objects/ab/<object_id>     object 文件
//! ```

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::util::{hex, parse_hex16, random16};

use super::{
    Capabilities, Config, Driver, DriverInfo, Limits, LocationId, ObjectId, ObjectStore, Stat,
    StorageError,
};

const MIB: u64 = 1024 * 1024;

/// 平台相关的几件事：新建的文件和目录只有属主能访问（Windows 上不设权限位）、
/// 设备号、目录落盘、可用空间。
mod sys {
    use std::fs::{DirBuilder, Metadata, OpenOptions};
    use std::io;
    use std::path::Path;

    pub trait Private {
        fn private(&mut self) -> &mut Self;
    }

    #[cfg(unix)]
    impl Private for OpenOptions {
        fn private(&mut self) -> &mut Self {
            std::os::unix::fs::OpenOptionsExt::mode(self, 0o600)
        }
    }
    #[cfg(unix)]
    impl Private for DirBuilder {
        fn private(&mut self) -> &mut Self {
            std::os::unix::fs::DirBuilderExt::mode(self, 0o700)
        }
    }
    #[cfg(not(unix))]
    impl Private for OpenOptions {
        fn private(&mut self) -> &mut Self {
            self
        }
    }
    #[cfg(not(unix))]
    impl Private for DirBuilder {
        fn private(&mut self) -> &mut Self {
            self
        }
    }

    /// 所在设备的编号，用来发现盘被换掉。Windows 上拿不到，恒为 0，
    /// 这时只在接入时核对身份标记。
    #[cfg(unix)]
    pub fn device_of(meta: &Metadata) -> u64 {
        std::os::unix::fs::MetadataExt::dev(meta)
    }
    #[cfg(not(unix))]
    pub fn device_of(_: &Metadata) -> u64 {
        0
    }

    /// 把目录项落盘。Windows 不能对目录做这件事，文件系统自己的日志保证目录项的顺序。
    #[cfg(unix)]
    pub fn sync_dir(path: &Path) -> io::Result<()> {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    pub fn sync_dir(_: &Path) -> io::Result<()> {
        Ok(())
    }

    /// （总空间，普通用户可用空间），单位字节。
    #[cfg(unix)]
    pub fn space(path: &Path) -> io::Result<(u64, u64)> {
        let s = rustix::fs::statvfs(path).map_err(io::Error::from)?;
        Ok((
            s.f_blocks.saturating_mul(s.f_frsize),
            s.f_bavail.saturating_mul(s.f_frsize),
        ))
    }
    #[cfg(windows)]
    pub fn space(path: &Path) -> io::Result<(u64, u64)> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: `wide` 以 0 结尾，三个输出指针指向有效的局部变量。
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((total, avail))
    }
}
use sys::{Private, device_of, sync_dir};

fn default_limits() -> Limits {
    Limits {
        min: 0,
        max: 1024 * MIB,
        preferred: 8 * MIB,
    }
}

/// 把 object 放到最终路径的方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkMode {
    /// 硬链接再删除临时文件：目标存在则失败，不会覆盖。
    HardLink,
    /// 文件系统不支持硬链接时：在实例内按 id 串行，确认目标不存在再改名。
    Rename,
}

/// 本地目录驱动。配置项：
/// - `path`（必填）：根目录，必须已经存在；
/// - `max_object_size`（可选）：object 大小的硬上限，字节；
/// - `link`（可选）：`hardlink`（默认）或 `rename`，放置文件的方式。
#[derive(Default)]
pub struct LocalDirDriver;

struct Parsed {
    path: PathBuf,
    limits: Limits,
    link: LinkMode,
}

fn parse(config: &Config) -> Result<Parsed, String> {
    let path = config
        .get("path")
        .filter(|p| !p.is_empty())
        .ok_or("缺少配置项 path")?;
    let mut limits = default_limits();
    if let Some(v) = config.get("max_object_size") {
        limits.max = v
            .parse()
            .map_err(|_| format!("max_object_size 不是整数：{v}"))?;
        limits.preferred = limits.preferred.min(limits.max);
    }
    let link = match config.get("link") {
        None | Some("hardlink") => LinkMode::HardLink,
        Some("rename") => LinkMode::Rename,
        Some(other) => return Err(format!("link 只能是 hardlink 或 rename：{other}")),
    };
    Ok(Parsed {
        path: PathBuf::from(path),
        limits,
        link,
    })
}

/// 把 I/O 错误归入存储层的错误分类。
fn classify(e: &io::Error) -> StorageError {
    use io::ErrorKind::*;
    match e.kind() {
        NotFound => StorageError::Unavailable,
        StorageFull | QuotaExceeded => StorageError::NoSpace,
        ReadOnlyFilesystem => StorageError::ReadOnly,
        PermissionDenied => StorageError::NeedsAttention(format!("没有权限：{e}")),
        Interrupted | TimedOut | WouldBlock => StorageError::Transient(e.to_string()),
        _ => StorageError::Transient(e.to_string()),
    }
}

/// 创建目录（含上级）。新建出来的每一级都要把它的名字写进上一级并落盘，
/// 否则崩溃后新目录里已经落盘的 object 会因为目录项丢失而找不到。
fn make_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cur = Some(path);
    while let Some(p) = cur {
        if p.as_os_str().is_empty() || p.is_dir() {
            break;
        }
        missing.push(p);
        cur = p.parent();
    }
    for p in missing.iter().rev() {
        match DirBuilder::new().private().create(p) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        if let Some(parent) = p.parent() {
            sync_dir(if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            })?;
        }
    }
    Ok(())
}

impl Driver for LocalDirDriver {
    fn info(&self) -> DriverInfo {
        DriverInfo {
            name: "local-dir".into(),
            description: "把 object 存成本地目录下的文件".into(),
            default_limits: default_limits(),
            capabilities: Capabilities::default(),
        }
    }

    fn check(&self, config: &Config) -> Result<(), String> {
        let p = parse(config)?;
        let meta =
            fs::metadata(&p.path).map_err(|e| format!("无法访问 {}：{e}", p.path.display()))?;
        if !meta.is_dir() {
            return Err(format!("{} 不是目录", p.path.display()));
        }
        fs::read_dir(&p.path).map_err(|e| format!("目录不可读：{e}"))?;
        // 已有身份标记的目录只能只读接入，这里不再要求可写。
        if p.path.join(".location").exists() {
            return Ok(());
        }
        probe_writable(&p.path).map_err(|e| format!("目录不可写，或文件系统缺少需要的操作：{e}"))
    }

    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError> {
        let p = parse(config).map_err(StorageError::NeedsAttention)?;
        Ok(Box::new(LocalStore::open(p)?))
    }
}

/// 在目录里实测创建、`fsync`、硬链接、改名和删除，完成后清理。
fn probe_writable(root: &Path) -> io::Result<()> {
    let dir = root.join(format!(".probe-{}", hex(&random16())));
    make_dir(&dir)?;
    let result = (|| {
        let a = dir.join("a");
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(&a)?;
        f.write_all(b"probe")?;
        f.sync_all()?;
        fs::hard_link(&a, dir.join("b"))?;
        fs::rename(dir.join("b"), dir.join("c"))?;
        sync_dir(&dir)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

struct Inner {
    /// 持有独占锁的文件；`None` 表示已经关闭。
    lock: Option<File>,
    /// 接入时读到的身份标记，用于设备变化时重新核对。
    expected: Option<LocationId>,
}

pub struct LocalStore {
    root: PathBuf,
    limits: Limits,
    link: LinkMode,
    device: u64,
    inner: Mutex<Inner>,
    /// `Rename` 方式下，保证“确认不存在再改名”不被同一实例内的并发打断。
    place: Mutex<()>,
}

impl LocalStore {
    fn open(p: Parsed) -> Result<Self, StorageError> {
        let meta = fs::metadata(&p.path).map_err(|e| classify(&e))?;
        if !meta.is_dir() {
            return Err(StorageError::NeedsAttention(format!(
                "{} 不是目录",
                p.path.display()
            )));
        }
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .private()
            .open(p.path.join(".lock"))
            .map_err(|e| classify(&e))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(StorageError::NeedsAttention(
                    "目录已被另一个实例占用".into(),
                ));
            }
            Err(fs::TryLockError::Error(e)) => return Err(classify(&e)),
        }
        let store = Self {
            root: p.path,
            limits: p.limits,
            link: p.link,
            device: device_of(&meta),
            inner: Mutex::new(Inner {
                lock: Some(lock),
                expected: None,
            }),
            place: Mutex::new(()),
        };
        // 持有独占锁，所以 incoming/ 下遗留的文件必是崩溃留下的。
        let incoming = store.root.join("incoming");
        if let Ok(entries) = fs::read_dir(&incoming) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(store)
    }

    fn marker(&self) -> PathBuf {
        self.root.join(".location")
    }

    fn read_identity(&self) -> Result<Option<LocationId>, StorageError> {
        match fs::read_to_string(self.marker()) {
            Ok(s) => parse_hex16(&s)
                .map(|b| Some(LocationId(b)))
                .ok_or_else(|| StorageError::NeedsAttention("身份标记内容无法识别".into())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 标记不存在，区分“目录不见了”和“这个目录没有标记”。
                if self.root.is_dir() {
                    Ok(None)
                } else {
                    Err(StorageError::Unavailable)
                }
            }
            Err(e) => Err(classify(&e)),
        }
    }

    /// 每次调用前的检查：没有关闭，目录还在，所在设备没有变（盘没被换掉或没挂载）。
    fn guard(&self) -> Result<(), StorageError> {
        let inner = self.inner.lock().unwrap();
        if inner.lock.is_none() {
            return Err(StorageError::Unavailable);
        }
        let meta = fs::metadata(&self.root).map_err(|e| classify(&e))?;
        if device_of(&meta) != self.device {
            // 设备变了：重新核对标记，和接入时一致才继续。
            let now = self.read_identity()?;
            if inner.expected.is_none() || now != inner.expected {
                return Err(StorageError::IdentityMismatch);
            }
        }
        Ok(())
    }

    fn object_path(&self, id: ObjectId) -> PathBuf {
        let h = hex(&id.0);
        self.root.join("objects").join(&h[0..2]).join(&h)
    }
}

impl ObjectStore for LocalStore {
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError> {
        self.guard()?;
        let target = self.object_path(id);
        let incoming = self.root.join("incoming");
        make_dir(&incoming).map_err(|e| classify(&e))?;
        let tmp = incoming.join(format!("{}.{}", hex(&id.0), &hex(&random16())[..8]));
        let written = (|| {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .private()
                .open(&tmp)?;
            f.write_all(data)?;
            f.sync_all()
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(classify(&e));
        }
        let parent = target.parent().expect("object 路径总有父目录");
        if let Err(e) = make_dir(parent) {
            let _ = fs::remove_file(&tmp);
            return Err(classify(&e));
        }
        let placed = match self.link {
            LinkMode::HardLink => match fs::hard_link(&tmp, &target) {
                Ok(()) => {
                    let _ = fs::remove_file(&tmp);
                    Ok(())
                }
                Err(e) => Err(e),
            },
            LinkMode::Rename => {
                let _serial = self.place.lock().unwrap();
                if target.exists() {
                    Err(io::Error::from(io::ErrorKind::AlreadyExists))
                } else {
                    fs::rename(&tmp, &target)
                }
            }
        };
        match placed {
            Ok(()) => sync_dir(parent).map_err(|e| classify(&e)),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if e.kind() == io::ErrorKind::AlreadyExists {
                    Err(StorageError::AlreadyExists)
                } else {
                    Err(classify(&e))
                }
            }
        }
    }

    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError> {
        self.guard()?;
        let mut f = match File::open(self.object_path(id)) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // 目录整个不见了是不可用，只是这个 object 不在才是不存在。
                self.guard_root_present()?;
                return Err(StorageError::NotFound);
            }
            Err(e) => return Err(classify(&e)),
        };
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).map_err(|e| classify(&e))?;
        Ok(buf)
    }

    fn delete(&self, id: ObjectId) -> Result<(), StorageError> {
        self.guard()?;
        match fs::remove_file(self.object_path(id)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.guard_root_present()?;
                Err(StorageError::NotFound)
            }
            Err(e) => Err(classify(&e)),
        }
    }

    fn stat(&self) -> Result<Stat, StorageError> {
        self.guard()?;
        let (total, free) = sys::space(&self.root).map_err(|e| classify(&e))?;
        Ok(Stat {
            total: Some(total),
            free: Some(free),
        })
    }

    fn limits(&self) -> Limits {
        self.limits
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn identity(&self) -> Result<Option<LocationId>, StorageError> {
        self.guard()?;
        let id = self.read_identity()?;
        self.inner.lock().unwrap().expected = id;
        Ok(id)
    }

    fn init(&self, id: LocationId) -> Result<(), StorageError> {
        self.guard()?;
        let mut f = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .private()
            .open(self.marker())
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(StorageError::AlreadyExists);
            }
            Err(e) => return Err(classify(&e)),
        };
        f.write_all(hex(&id.0).as_bytes())
            .map_err(|e| classify(&e))?;
        f.sync_all().map_err(|e| classify(&e))?;
        make_dir(&self.root.join("incoming")).map_err(|e| classify(&e))?;
        make_dir(&self.root.join("objects")).map_err(|e| classify(&e))?;
        sync_dir(&self.root).map_err(|e| classify(&e))?;
        self.inner.lock().unwrap().expected = Some(id);
        Ok(())
    }

    fn close(&self) -> Result<(), StorageError> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(lock) = inner.lock.take() {
            let _ = lock.unlock();
        }
        Ok(())
    }
}

impl LocalStore {
    fn guard_root_present(&self) -> Result<(), StorageError> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(StorageError::Unavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn oid(n: u8) -> ObjectId {
        ObjectId([n; 16])
    }

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    fn open(dir: &Path, extra: &[(&str, &str)]) -> Result<Box<dyn ObjectStore>, StorageError> {
        let mut config = Config::new().with("path", dir.to_str().unwrap());
        for (k, v) in extra {
            config = config.with(k, v);
        }
        LocalDirDriver.open(&config)
    }

    fn fresh() -> (tempfile::TempDir, Box<dyn ObjectStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path(), &[]).unwrap();
        store.init(lid(1)).unwrap();
        (dir, store)
    }

    #[test]
    fn round_trip_and_layout() {
        let (dir, s) = fresh();
        s.put(oid(0xab), b"hello").unwrap();
        assert_eq!(s.get(oid(0xab)).unwrap(), b"hello");
        let name = hex(&[0xab; 16]);
        let path = dir.path().join("objects").join("ab").join(&name);
        assert!(path.is_file(), "{path:?}");
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&path).unwrap().permissions())
                & 0o777,
            0o600
        );
        // 写完之后 incoming 里不留文件。
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
        s.delete(oid(0xab)).unwrap();
        assert_eq!(s.get(oid(0xab)), Err(StorageError::NotFound));
    }

    #[test]
    fn put_is_create_only_and_leaves_nothing_behind() {
        let (dir, s) = fresh();
        s.put(oid(1), b"first").unwrap();
        assert_eq!(s.put(oid(1), b"second"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"first");
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
    }

    #[test]
    fn rename_mode_behaves_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[("link", "rename")]).unwrap();
        s.init(lid(1)).unwrap();
        s.put(oid(1), b"first").unwrap();
        assert_eq!(s.put(oid(1), b"second"), Err(StorageError::AlreadyExists));
        assert_eq!(s.get(oid(1)).unwrap(), b"first");
        assert_eq!(
            fs::read_dir(dir.path().join("incoming")).unwrap().count(),
            0
        );
    }

    #[test]
    fn identity_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        assert_eq!(s.identity().unwrap(), None);
        s.init(lid(7)).unwrap();
        assert_eq!(s.identity().unwrap(), Some(lid(7)));
        assert_eq!(s.init(lid(8)), Err(StorageError::AlreadyExists));
        s.close().unwrap();
        // 重新接入读到同一个标记。
        let again = open(dir.path(), &[]).unwrap();
        assert_eq!(again.identity().unwrap(), Some(lid(7)));
    }

    #[test]
    fn second_instance_is_refused_until_the_first_closes() {
        let dir = tempfile::tempdir().unwrap();
        let first = open(dir.path(), &[]).unwrap();
        let second = open(dir.path(), &[]);
        assert!(matches!(second, Err(StorageError::NeedsAttention(_))));
        first.close().unwrap();
        assert!(open(dir.path(), &[]).is_ok());
    }

    #[test]
    fn closed_store_is_unavailable() {
        let (_dir, s) = fresh();
        s.close().unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(1), b"x"), Err(StorageError::Unavailable));
    }

    #[test]
    fn leftovers_in_incoming_are_removed_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[]).unwrap();
        s.init(lid(1)).unwrap();
        s.close().unwrap();
        let leftover = dir.path().join("incoming").join("crashed.deadbeef");
        fs::write(&leftover, b"half written").unwrap();
        let _s = open(dir.path(), &[]).unwrap();
        assert!(!leftover.exists());
    }

    // Windows 不允许改名正被占用的目录，也拿不到设备号。
    #[cfg(unix)]
    #[test]
    fn a_vanished_directory_is_unavailable_not_missing() {
        let (dir, s) = fresh();
        s.put(oid(1), b"x").unwrap();
        let moved = dir.path().with_extension("moved");
        fs::rename(dir.path(), &moved).unwrap();
        assert_eq!(s.get(oid(1)), Err(StorageError::Unavailable));
        assert_eq!(s.put(oid(2), b"y"), Err(StorageError::Unavailable));
        assert_eq!(s.stat(), Err(StorageError::Unavailable));
        fs::rename(&moved, dir.path()).unwrap();
        assert_eq!(s.get(oid(1)).unwrap(), b"x");
    }

    #[test]
    fn stat_reports_real_space() {
        let (_dir, s) = fresh();
        let st = s.stat().unwrap();
        assert!(st.total.unwrap() > 0);
        assert!(st.free.unwrap() <= st.total.unwrap());
    }

    #[test]
    fn check_validates_config() {
        let dir = tempfile::tempdir().unwrap();
        let d = LocalDirDriver;
        let ok = Config::new().with("path", dir.path().to_str().unwrap());
        assert!(d.check(&ok).is_ok());
        assert!(d.check(&Config::new()).is_err());
        assert!(
            d.check(&Config::new().with("path", "/no/such/dir/at/all"))
                .is_err()
        );
        let file = dir.path().join("a_file");
        fs::write(&file, b"x").unwrap();
        assert!(
            d.check(&Config::new().with("path", file.to_str().unwrap()))
                .is_err()
        );
        assert!(d.check(&ok.clone().with("link", "magic")).is_err());
        assert!(d.check(&ok.with("max_object_size", "big")).is_err());
        // 检查不会在目录里留下任何东西。
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn limits_follow_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path(), &[("max_object_size", "1000")]).unwrap();
        assert_eq!(s.limits().max, 1000);
    }

    #[test]
    fn concurrent_puts_of_one_id_have_one_winner() {
        let (_dir, s) = fresh();
        let s: Arc<dyn ObjectStore> = Arc::from(s);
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
    }

    #[test]
    fn matches_the_reference_model() {
        use proptest::prelude::*;
        use proptest::test_runner::{Config as PConfig, TestRunner};
        let dir = tempfile::tempdir().unwrap();
        let counter = std::cell::Cell::new(0u32);
        let mut runner = TestRunner::new(PConfig::with_cases(40));
        runner
            .run(
                &crate::testkit::object_store::actions_strategy(),
                |actions| {
                    // 每个用例用自己的子目录，互不影响。
                    counter.set(counter.get() + 1);
                    let sub = dir.path().join(format!("case{}", counter.get()));
                    fs::create_dir(&sub).unwrap();
                    let mode = if counter.get().is_multiple_of(2) {
                        "rename"
                    } else {
                        "hardlink"
                    };
                    let store = open(&sub, &[("link", mode)]).unwrap();
                    store.init(lid(1)).unwrap();
                    crate::testkit::object_store::run_actions(store.as_ref(), &actions)
                        .map_err(TestCaseError::fail)
                },
            )
            .unwrap();
    }
}
