//! 常驻进程里的挂载：可以同时有多个，把文件系统（或其中一个子目录）挂到不同的目录，
//! 共用同一个文件系统对象。挂载列表以系统里实际的挂载状态为准：用户在外面卸载了，
//! 下次查看时它就从列表里消失。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use filestore_core::naming::Fs;

pub struct Info {
    pub mountpoint: PathBuf,
    pub subtree: String,
    pub read_only: bool,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
struct Entry {
    info: Info,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    handle: filestore_fuse::Mounted,
}

pub struct Mounts {
    #[allow(dead_code)]
    fs: Arc<Fs>,
    list: Mutex<Vec<Entry>>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Mounts {
    pub fn new(fs: Arc<Fs>) -> Self {
        Self {
            fs,
            list: Mutex::new(Vec::new()),
        }
    }

    /// 去掉已经被外部卸载的挂载。
    fn prune(list: &mut Vec<Entry>) {
        list.retain(|e| filestore_fuse::is_mounted(&e.info.mountpoint));
    }

    pub fn mount(
        &self,
        mountpoint: &Path,
        subtree: &str,
        read_only: bool,
        allow_other: bool,
    ) -> Result<(), String> {
        let mountpoint = std::path::absolute(mountpoint).map_err(|e| e.to_string())?;
        match std::fs::metadata(&mountpoint) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} 不是目录", mountpoint.display())),
            Err(e) => return Err(format!("挂载点 {}：{e}", mountpoint.display())),
        }
        use filestore_core::naming::path::resolve;
        use filestore_core::naming::{Ctx, Kind};
        let ino = resolve(&self.fs, &Ctx::root(), subtree)?;
        if self.fs.getattr(ino).map_err(|e| e.to_string())?.kind != Kind::Dir {
            return Err(format!("{subtree} 不是目录"));
        }
        let mut list = self.list.lock().unwrap();
        Self::prune(&mut list);
        if list.iter().any(|e| e.info.mountpoint == mountpoint) {
            return Err(format!("{} 已经挂载了", mountpoint.display()));
        }
        let opts = filestore_fuse::MountOptions {
            allow_other,
            read_only,
            root: ino,
        };
        let handle = filestore_fuse::spawn(self.fs.clone(), &mountpoint, &opts).map_err(|e| {
            format!(
                "挂载 {} 失败：{e}（需要安装 FUSE：Linux 的 fuse3，macOS 的 macFUSE）",
                mountpoint.display()
            )
        })?;
        list.push(Entry {
            info: Info {
                mountpoint,
                subtree: subtree.to_string(),
                read_only,
            },
            handle,
        });
        Ok(())
    }

    pub fn umount(&self, mountpoint: &Path) -> Result<(), String> {
        let mountpoint = std::path::absolute(mountpoint).map_err(|e| e.to_string())?;
        let mut list = self.list.lock().unwrap();
        Self::prune(&mut list);
        let Some(i) = list.iter().position(|e| e.info.mountpoint == mountpoint) else {
            return Err(format!("{} 不是这个服务挂载的", mountpoint.display()));
        };
        list[i].handle.unmount().map_err(|e| {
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
            if let Err(err) = e.handle.unmount() {
                failed.push(format!("{}：{err}", e.info.mountpoint.display()));
            }
        }
        failed
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Mounts {
    pub fn new(fs: Arc<Fs>) -> Self {
        Self {
            fs,
            list: Mutex::new(Vec::new()),
        }
    }
    pub fn mount(&self, _: &Path, _: &str, _: bool, _: bool) -> Result<(), String> {
        Err("这个系统上的挂载还不能由运行中的服务管理；请用 mount 命令前台运行，或用 WebDAV".into())
    }
    pub fn umount(&self, _: &Path) -> Result<(), String> {
        Err("这个系统上还没有可管理的挂载".into())
    }
    pub fn list(&self) -> Vec<Info> {
        let _ = &self.list;
        Vec::new()
    }
    pub fn unmount_all(&self) -> Vec<String> {
        Vec::new()
    }
}
