//! 常驻进程里的挂载：可以同时有多个，把文件系统（或其中一个子目录）挂到不同的目录
//! （Windows 上是盘符），共用同一个文件系统对象。挂载列表以系统里实际的挂载状态为准：
//! 用户在外面卸载了，下次查看时它就从列表里消失。
//!
//! 各平台的差别都在下面的 `sys` 模块里：Linux 和 macOS 用 FUSE，Windows 用 WinFsp。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use filestore_core::naming::path::resolve;
use filestore_core::naming::{Ctx, Fs, Kind};

pub struct Info {
    pub mountpoint: PathBuf,
    pub subtree: String,
    pub read_only: bool,
}

struct Entry {
    info: Info,
    handle: sys::Handle,
    since: std::time::Instant,
}

pub struct Mounts {
    fs: Arc<Fs>,
    list: Mutex<Vec<Entry>>,
}

/// 挂载点的规范写法：Linux 和 macOS 是绝对路径，Windows 的盘符写成 `Z:`。
/// 命令行和常驻进程的当前目录不同，所以发请求之前要先规范化。
pub fn normalize(p: &Path) -> Result<PathBuf, String> {
    sys::normalize(p)
}

impl Mounts {
    pub fn new(fs: Arc<Fs>) -> Self {
        Self {
            fs,
            list: Mutex::new(Vec::new()),
        }
    }

    pub fn supported(&self) -> bool {
        sys::SUPPORTED
    }

    /// 去掉已经被外部卸载的挂载。
    fn prune(list: &mut Vec<Entry>) {
        // 刚挂上的几秒内不判断：有的系统挂载点要过一会儿才在系统里显示出来。
        list.retain(|e| {
            e.since.elapsed() < std::time::Duration::from_secs(3) || sys::alive(&e.info.mountpoint)
        });
    }

    pub fn mount(
        &self,
        mountpoint: &Path,
        subtree: &str,
        read_only: bool,
        allow_other: bool,
    ) -> Result<(), String> {
        if !sys::SUPPORTED {
            return Err(sys::UNSUPPORTED.into());
        }
        let mountpoint = sys::normalize(mountpoint)?;
        sys::check_mountpoint(&mountpoint)?;
        let ino = resolve(&self.fs, &Ctx::root(), subtree)?;
        if self.fs.getattr(ino).map_err(|e| e.to_string())?.kind != Kind::Dir {
            return Err(format!("{subtree} 不是目录"));
        }
        let mut list = self.list.lock().unwrap();
        Self::prune(&mut list);
        if list.iter().any(|e| e.info.mountpoint == mountpoint) {
            return Err(format!("{} 已经挂载了", mountpoint.display()));
        }
        let handle = sys::mount(&self.fs, &mountpoint, ino, read_only, allow_other)?;
        list.push(Entry {
            info: Info {
                mountpoint,
                subtree: subtree.to_string(),
                read_only,
            },
            handle,
            since: std::time::Instant::now(),
        });
        Ok(())
    }

    pub fn umount(&self, mountpoint: &Path) -> Result<(), String> {
        let mountpoint = sys::normalize(mountpoint)?;
        let mut list = self.list.lock().unwrap();
        Self::prune(&mut list);
        let Some(i) = list.iter().position(|e| e.info.mountpoint == mountpoint) else {
            return Err(format!("{} 不是这个服务挂载的", mountpoint.display()));
        };
        sys::unmount(&mut list[i].handle).map_err(|e| {
            format!(
                "卸载 {} 失败：{e}（可能有程序正在使用它，关掉后再试）",
                mountpoint.display()
            )
        })?;
        list.remove(i);
        Ok(())
    }

    pub fn list(&self) -> Vec<Info> {
        let mut list = self.list.lock().unwrap();
        Self::prune(&mut list);
        list.iter()
            .map(|e| Info {
                mountpoint: e.info.mountpoint.clone(),
                subtree: e.info.subtree.clone(),
                read_only: e.info.read_only,
            })
            .collect()
    }

    /// 退出前卸载全部；忙的卸不掉，返回它们的说明。
    pub fn unmount_all(&self) -> Vec<String> {
        let mut list = self.list.lock().unwrap();
        let mut failed = Vec::new();
        for mut e in list.drain(..) {
            if let Err(err) = sys::unmount(&mut e.handle) {
                failed.push(format!("{}：{err}", e.info.mountpoint.display()));
            }
        }
        failed
    }
}

impl filestore_web::MountControl for Mounts {
    fn supported(&self) -> bool {
        Mounts::supported(self)
    }

    fn list(&self) -> Vec<filestore_web::MountInfo> {
        Mounts::list(self)
            .into_iter()
            .map(|m| filestore_web::MountInfo {
                mountpoint: m.mountpoint.display().to_string(),
                subtree: m.subtree,
                read_only: m.read_only,
            })
            .collect()
    }

    fn mount(
        &self,
        mountpoint: &str,
        subtree: &str,
        read_only: bool,
        allow_other: bool,
    ) -> Result<(), String> {
        Mounts::mount(self, Path::new(mountpoint), subtree, read_only, allow_other)
    }

    fn umount(&self, mountpoint: &str) -> Result<(), String> {
        Mounts::umount(self, Path::new(mountpoint))
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sys {
    use super::*;

    pub const SUPPORTED: bool = true;
    pub const UNSUPPORTED: &str = "";
    pub type Handle = filestore_fuse::Mounted;

    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        std::path::absolute(p).map_err(|e| e.to_string())
    }

    pub fn check_mountpoint(p: &Path) -> Result<(), String> {
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} 不是目录", p.display())),
            Err(e) => return Err(format!("挂载点 {}：{e}", p.display())),
        }
        // 挂在有内容的目录上，里面原来的东西会被盖住，看起来像丢了。
        match std::fs::read_dir(p) {
            Ok(mut d) => {
                if d.next().is_some() {
                    Err(format!("{} 不是空目录", p.display()))
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(format!("挂载点 {}：{e}", p.display())),
        }
    }

    pub fn alive(p: &Path) -> bool {
        filestore_fuse::is_mounted(p)
    }

    pub fn mount(
        fs: &Arc<Fs>,
        p: &Path,
        root: u64,
        read_only: bool,
        allow_other: bool,
    ) -> Result<Handle, String> {
        let opts = filestore_fuse::MountOptions {
            allow_other,
            read_only,
            root,
        };
        filestore_fuse::spawn(fs.clone(), p, &opts).map_err(|e| {
            format!(
                "挂载 {} 失败：{e}（需要安装 FUSE：Linux 的 fuse3，macOS 的 macFUSE）",
                p.display()
            )
        })
    }

    pub fn unmount(h: &mut Handle) -> Result<(), String> {
        h.unmount().map_err(|e| e.to_string())
    }
}

#[cfg(all(windows, feature = "winfsp"))]
mod sys {
    use super::*;

    pub const SUPPORTED: bool = true;
    pub const UNSUPPORTED: &str = "";
    pub struct Handle(Option<filestore_winfsp::Mounted>);

    fn drive(p: &Path) -> Option<String> {
        let s = p.to_str()?.trim_end_matches(['\\', '/']);
        let b = s.as_bytes();
        (b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| s.to_ascii_uppercase())
    }

    /// 盘符写成 `Z:`；目录写成绝对路径。
    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        match drive(p) {
            Some(d) => Ok(PathBuf::from(d)),
            None => std::path::absolute(p).map_err(|e| e.to_string()),
        }
    }

    fn root_of(p: &Path) -> PathBuf {
        match drive(p) {
            Some(d) => PathBuf::from(format!("{d}\\")),
            None => p.to_path_buf(),
        }
    }

    /// WinFsp 的挂载点是一个还不存在的盘符或目录。
    pub fn check_mountpoint(p: &Path) -> Result<(), String> {
        if root_of(p).exists() {
            return Err(match drive(p) {
                Some(d) => format!("盘符 {d} 已被占用，请换一个"),
                None => format!(
                    "{} 已经存在；Windows 上挂载到目录要求它还不存在",
                    p.display()
                ),
            });
        }
        Ok(())
    }

    pub fn alive(p: &Path) -> bool {
        root_of(p).exists()
    }

    pub fn mount(
        fs: &Arc<Fs>,
        p: &Path,
        root: u64,
        read_only: bool,
        _allow_other: bool,
    ) -> Result<Handle, String> {
        use std::sync::OnceLock;
        static INIT: OnceLock<Result<(), String>> = OnceLock::new();
        INIT.get_or_init(|| filestore_winfsp::init().map_err(|e| format!("{e}；请先安装 WinFsp")))
            .clone()?;
        let opts = filestore_winfsp::MountOptions { root, read_only };
        filestore_winfsp::mount(fs.clone(), p.to_str(), &opts).map(|m| Handle(Some(m)))
    }

    pub fn unmount(h: &mut Handle) -> Result<(), String> {
        if let Some(m) = h.0.take() {
            m.stop();
        }
        Ok(())
    }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    all(windows, feature = "winfsp")
)))]
mod sys {
    use super::*;

    pub const SUPPORTED: bool = false;
    pub const UNSUPPORTED: &str = "这个版本不带挂载；请用 WebDAV（/dav/）。Windows 上要挂载需要安装 WinFsp 并使用带 winfsp 特性的版本";
    pub struct Handle;

    pub fn normalize(p: &Path) -> Result<PathBuf, String> {
        Ok(p.to_path_buf())
    }
    pub fn check_mountpoint(_: &Path) -> Result<(), String> {
        Ok(())
    }
    pub fn alive(_: &Path) -> bool {
        false
    }
    pub fn mount(_: &Arc<Fs>, _: &Path, _: u64, _: bool, _: bool) -> Result<Handle, String> {
        Err(UNSUPPORTED.into())
    }
    pub fn unmount(_: &mut Handle) -> Result<(), String> {
        Ok(())
    }
}
