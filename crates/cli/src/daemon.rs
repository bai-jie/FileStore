//! 常驻进程（serve、mount）：独占元数据库的锁、后台维护、网页界面和命令行接口。

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use filestore_core::clock::SystemClock;

use crate::blob::blob;
use crate::cli::*;
use crate::open::*;
use crate::{files, mounts, remote};

/// 守护进程（serve、mount）运行期间持有的锁：同一个元数据库只能有一个守护进程，
/// 其他命令靠它判断能不能改动文件和目录。放在元数据库旁边的一个小文件里。
pub(crate) struct DaemonLock(#[allow(dead_code)] std::fs::File);

pub(crate) fn daemon_lock_path(db: &std::path::Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".daemon");
    PathBuf::from(name)
}

pub(crate) const DAEMON_RUNNING: &str = "serve 或 mount 正在使用这个元数据库，现在不能从命令行改动文件和目录\
    （会和它内存里的状态冲突）。请通过它的网页界面或 WebDAV 操作，或先停止它；查看类的命令不受影响。";

impl DaemonLock {
    pub(crate) fn acquire(db: &std::path::Path) -> Result<Self, Failure> {
        let path = daemon_lock_path(db);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}：{e}", path.display()))?;
        match f.try_lock() {
            Ok(()) => {
                // 上一个常驻进程崩溃时可能留下连接信息，新的会在启动后重新写入。
                let _ = std::fs::remove_file(remote::endpoint_path(db));
                Ok(Self(f))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                Err("另一个 serve、mount 或正在改动数据的命令正在使用这个元数据库".into())
            }
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}：{e}", path.display())),
        }
    }

    /// 命令要改动文件和目录之前调用：有守护进程在运行就拒绝。返回的锁要持有到命令结束，
    /// 这样命令执行期间守护进程也起不来，不会出现“检查完才启动”的空档。
    pub(crate) fn hold_while_modifying(
        db: &std::path::Path,
    ) -> Result<Option<std::fs::File>, Failure> {
        if !db.exists() {
            return Ok(None);
        }
        let path = daemon_lock_path(db);
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}：{e}", path.display()))?;
        match f.try_lock_shared() {
            Ok(()) => Ok(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => Err(DAEMON_RUNNING.into()),
            Err(std::fs::TryLockError::Error(e)) => Err(format!("{}：{e}", path.display())),
        }
    }
}

/// 这条命令会不会改动文件、目录或数据。存储位置和策略的设置不算：运行中的守护进程会
/// 重新读取它们。
pub(crate) fn modifies_files(c: &Command) -> bool {
    use files::{FileCommand as F, XattrCommand as X};
    match c {
        Command::File(
            F::Ls { .. }
            | F::Stat { .. }
            | F::Cat { .. }
            | F::Xattr(X::Get { .. } | X::List { .. }),
        ) => false,
        Command::File(_) => true,
        Command::Blob(
            BlobCommand::List | BlobCommand::Length { .. } | BlobCommand::Read { .. },
        ) => false,
        Command::Blob(_) => true,
        Command::Location(LocationCommand::Remove { .. }) => true,
        Command::Maintain(MaintainCommand::Status) => false,
        Command::Maintain(_) => true,
        _ => false,
    }
}

pub(crate) struct Daemon {
    pub(crate) _lock: DaemonLock,
    pub(crate) listener: remote::Listener,
    pub(crate) mounts: Arc<mounts::Mounts>,
    pub(crate) fs: Arc<filestore_core::naming::Fs>,
    pub(crate) maintainer: filestore_core::maintenance::Maintainer,
    pub(crate) web: Option<filestore_web::Server>,
}

impl Daemon {
    pub(crate) fn stop(self) {
        self.listener.stop();
        for f in self.mounts.unmount_all() {
            eprintln!("没能卸载 {f}");
        }
        if let Some(w) = self.web {
            w.stop();
        }
        self.maintainer.stop();
    }
}

/// 启动后台维护，可选地启动网页界面。
pub(crate) fn start_daemon(o: Opened, web: Option<&str>) -> Result<Daemon, Failure> {
    use filestore_core::maintenance::Event;
    let lock = DaemonLock::acquire(&o.db_path)?;
    eprintln!(
        "元数据库：{}（记录文件名、目录和文件在哪些存储位置，请定期备份：filestore metadata backup）",
        o.db_path.display()
    );
    let fs = Arc::new(
        filestore_core::naming::Fs::new(o.meta.clone(), o.layer.clone(), Arc::new(SystemClock))
            .map_err(|e| e.to_string())?,
    );
    // 命令行在发现常驻进程时，把文件和 blob 命令转给它执行。
    let mounts = Arc::new(mounts::Mounts::new(fs.clone()));
    let handler: Arc<remote::Handler> = {
        let (fs, layer, mounts) = (fs.clone(), o.layer.clone(), mounts.clone());
        Arc::new(
            move |args: Vec<String>, stdin: &mut dyn Read, out: &mut dyn Write| {
                let cli = Cli::try_parse_from(std::iter::once("filestore".to_string()).chain(args))
                    .map_err(|e| e.to_string())?;
                let mut io = files::Io { stdin, out };
                match cli.command {
                    // 本地文件由命令行那一侧读写，内容经输入输出传过来。
                    Command::File(mut cmd) => {
                        if let files::FileCommand::Put { file, .. } = &mut cmd {
                            *file = None;
                        }
                        files::run(&fs, cmd, &mut io)
                    }
                    Command::Blob(mut cmd) => {
                        match &mut cmd {
                            BlobCommand::Write { file, .. } => *file = None,
                            BlobCommand::Read { out, .. } => *out = None,
                            _ => {}
                        }
                        blob(&layer, cmd, &mut io)
                    }
                    Command::Mount {
                        mountpoint,
                        allow_other,
                        web,
                        subtree,
                        read_only,
                    } => {
                        if web.is_some() {
                            return Err("服务已经在运行，网页界面请用它自己的地址".into());
                        }
                        mounts.mount(&mountpoint, &subtree, read_only, allow_other)?;
                        files::outln!(io, "已挂载 {}", mountpoint.display());
                        Ok(())
                    }
                    Command::Umount { mountpoint } => {
                        mounts.umount(&mountpoint)?;
                        files::outln!(io, "已卸载 {}", mountpoint.display());
                        Ok(())
                    }
                    Command::Mounts => {
                        let list = mounts.list();
                        if list.is_empty() {
                            files::outln!(io, "没有挂载");
                        }
                        for m in list {
                            files::outln!(
                                io,
                                "{}  文件系统的 {}{}",
                                m.mountpoint.display(),
                                m.subtree,
                                if m.read_only { "  只读" } else { "" }
                            );
                        }
                        Ok(())
                    }
                    _ => Err("这条命令不能转给运行中的服务".into()),
                }
            },
        )
    };
    let listener = remote::Listener::start(&o.db_path, handler)
        .map_err(|e| format!("无法开启命令行接口：{e}"))?;
    let events = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = events.clone();
    let maintainer = filestore_core::maintenance::Maintainer::start(
        o.layer.clone(),
        {
            let live = o.live.clone();
            move || live.managed()
        },
        o.live.clone(),
        Default::default(),
        move |e| {
            let line = match e {
                Event::ViewChanged => Some("存储位置状态有变化，开始调和".to_string()),
                Event::Reconciled(r) if r.copied + r.removed + r.failed > 0 => Some(format!(
                    "调和：复制 {}，移除 {}，未满足 {}，出错 {}",
                    r.copied, r.removed, r.unsatisfied, r.failed
                )),
                Event::Reclaimed(n) if n > 0 => Some(format!("回收了 {n} 个 object")),
                Event::Evicted(n) => Some(format!("淘汰了 {n} 份过期的缓存副本")),
                Event::Failed(m) => Some(format!("后台任务出错：{m}")),
                _ => None,
            };
            if let Some(line) = line {
                eprintln!("{line}");
                let mut l = log.lock().unwrap();
                l.push(line);
                if l.len() > 200 {
                    l.remove(0);
                }
            }
        },
    );
    let web = match web {
        Some(addr) => {
            let svc = Arc::new(filestore_web::Services {
                fs: fs.clone(),
                meta: o.meta.clone(),
                layer: o.layer.clone(),
                live: o.live.clone(),
                problems: o.attached.problems.clone(),
                events,
                db_path: o.db_path.display().to_string(),
                mounts: Some(mounts.clone()),
            });
            let server = filestore_web::serve(svc, addr).map_err(|e| format!("{addr}：{e}"))?;
            eprintln!("网页界面：http://{}/", server.addr);
            eprintln!("WebDAV：http://{}/dav/", server.addr);
            Some(server)
        }
        None => None,
    };
    Ok(Daemon {
        _lock: lock,
        listener,
        mounts,
        fs,
        maintainer,
        web,
    })
}
