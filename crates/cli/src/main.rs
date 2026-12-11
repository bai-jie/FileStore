//! 命令行：只调用核心库，不含逻辑。
//!
//! 每条命令直接打开元数据库执行（没有守护进程），退出时一切已经落盘。

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

mod files;
mod mounts;
mod remote;

use clap::{Parser, Subcommand};
use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{BlobId, DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::Intent;
use filestore_core::policy_store::{self, StoredPolicy};
use filestore_core::storage::{Config, builtin_drivers};

const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Parser)]
#[command(name = "filestore", about = "多存储位置的虚拟文件存储")]
struct Cli {
    /// 元数据库的路径，也就是文件系统的标识；不指定时用各平台的默认位置
    #[arg(long, env = "FILESTORE_DB", global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 文件系统
    #[command(subcommand)]
    Fs(FsCommand),
    /// 存储位置
    #[command(subcommand)]
    Location(LocationCommand),
    /// 元数据库：路径、备份、恢复、检查
    #[command(subcommand)]
    Metadata(MetadataCommand),
    /// blob（字节串）
    #[command(subcommand)]
    Blob(BlobCommand),
    /// 维护
    #[command(subcommand)]
    Maintain(MaintainCommand),
    /// 把文件系统挂载到一个目录（Windows 上是盘符，如 Z:），前台运行；Ctrl-C 卸载
    ///
    /// Linux 用 FUSE，macOS 用 macFUSE，Windows 用 WinFsp（需要带 winfsp 特性的版本）。
    Mount {
        mountpoint: PathBuf,
        /// 允许其他用户访问（需要 /etc/fuse.conf 启用 user_allow_other，超级用户除外）
        #[arg(long)]
        allow_other: bool,
        /// 同时提供网页界面，监听这个地址（例如 127.0.0.1:8080）
        #[arg(long)]
        web: Option<String>,
        /// 只挂载文件系统里的这个目录，它在挂载点上就是根目录
        #[arg(long, default_value = "/")]
        subtree: String,
        /// 只读挂载
        #[arg(long)]
        read_only: bool,
    },
    /// 卸载运行中的 serve 或 mount 挂载的目录
    Umount { mountpoint: PathBuf },
    /// 列出运行中的 serve 或 mount 当前的挂载
    Mounts,
    /// 不挂载，只运行后台维护和网页界面，Ctrl-C 退出
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
    },
    /// 文件和目录的操作：ls、cat、put、mkdir、rm、mv 等
    #[command(subcommand)]
    File(files::FileCommand),
}

#[derive(Subcommand)]
enum FsCommand {
    /// 创建文件系统：新建元数据库并定下创建后不可改的参数
    Create {
        /// tile 大小（字节），创建后不可改
        #[arg(long, default_value_t = DEFAULT_TILE_SIZE)]
        tile_size: u64,
    },
    /// 查看文件系统信息
    Info,
    /// 查看或设置放置策略（不带任何选项时显示当前策略）
    Policy {
        #[arg(long)]
        copies: Option<usize>,
        /// 读缓存位置，写成 标签=值；空串表示不用读缓存
        #[arg(long)]
        read_cache: Option<String>,
        /// 写缓存位置，写成 标签=值；空串表示不用写缓存
        #[arg(long)]
        write_cache: Option<String>,
        /// 缓存副本的有效期（秒，从最后一次读取起算）
        #[arg(long)]
        cache_ttl: Option<u64>,
        /// 分散条件：标签取值相同的存储位置至多放一份，例如 disk
        #[arg(long)]
        spread: Option<String>,
    },
}

/// 元数据库：记录文件名、目录结构和文件在哪些存储位置。只有它，没有文件内容。
#[derive(Subcommand)]
enum MetadataCommand {
    /// 显示当前使用的元数据库文件路径
    Path,
    /// 把元数据库的一致快照备份到一个新文件（可以在使用中进行）。只备份元数据，不含文件内容
    Backup { dest: PathBuf },
    /// 从元数据库备份恢复：校验后写成 --db 指定的新元数据库（该路径不能已存在）。
    /// 文件内容在存储位置里，不受影响
    Restore { source: PathBuf },
    /// 检查一个元数据库文件是否完整（默认检查当前的）
    Verify { file: Option<PathBuf> },
}

#[derive(Subcommand)]
enum LocationCommand {
    /// 添加存储位置
    Add {
        name: String,
        #[arg(long)]
        driver: String,
        /// 驱动的配置项，可重复，例如 -c path=/mnt/disk1
        #[arg(short, long = "config", value_name = "键=值")]
        config: Vec<String>,
    },
    /// 列出存储位置
    List,
    /// 接入并检查每个存储位置的状态：在线与否、空间
    Status,
    /// 这个存储位置上还有多少副本、其中多少只有这一份（排空的进度，也是移除前的预览）
    Usage { name: String },
    /// 移除存储位置的记录（不动里面的文件）。默认要求已经排空
    Remove {
        name: String,
        /// 即使这里还有副本也移除：只在这里有副本的数据从此读不到
        #[arg(long)]
        force: bool,
    },
    /// 改名
    Rename { name: String, new_name: String },
    /// 设置存储位置的标签（整体替换）或意图
    Set {
        name: String,
        /// 标签，可重复，例如 --tag media=ssd；给出任何 --tag 或 --clear-tags 时整体替换
        #[arg(long = "tag", value_name = "键=值")]
        tags: Vec<String>,
        #[arg(long)]
        clear_tags: bool,
        /// enabled、read-only、offline 或 draining
        #[arg(long)]
        intent: Option<String>,
    },
}

#[derive(Subcommand)]
enum BlobCommand {
    /// 创建 blob，打印它的 id
    Create,
    /// 列出 blob
    List,
    /// 查看长度
    Length { id: String },
    /// 读取并写到标准输出（或 --out 指定的文件）
    Read {
        id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        /// 读取的字节数，默认读到末尾
        #[arg(long)]
        length: Option<u64>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 从标准输入（或 --file 指定的文件）写入，结束时刷出
    Write {
        id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// 改变长度
    Truncate { id: String, length: u64 },
    /// 删除
    Delete { id: String },
}

#[derive(Subcommand)]
enum MaintainCommand {
    /// 概况：存储位置、策略、数据量，以及还有什么要处理
    Status,
    /// 物理删除已到期的待删除 object
    Reclaim,
    /// 让每个 object 的副本符合策略：补缺的，满足后清多余的
    Reconcile,
    /// 逐个副本核对大小和校验和，找出丢失和损坏的副本
    Check {
        /// 移除有问题的副本记录（另有好副本时才移除），之后调和会补回来
        #[arg(long)]
        repair: bool,
    },
}

type Failure = String;

/// 新建元数据库并定下 tile 大小，根目录属于当前用户（元数据库文件的属主）。
fn create_fs(db: &std::path::Path, tile_size: u64) -> Result<(), Failure> {
    if db.exists() {
        return Err(format!("{} 已经存在", db.display()));
    }
    if let Some(parent) = db.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}：{e}", parent.display()))?;
    }
    let meta = Meta::open(db).map_err(|e| e.to_string())?;
    meta.init_tile_size(tile_size).map_err(|e| e.to_string())?;
    let owner = std::fs::metadata(db).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let (uid, gid) = {
        use std::os::unix::fs::MetadataExt;
        (owner.uid(), owner.gid())
    };
    #[cfg(not(unix))]
    let (uid, gid) = {
        let _ = &owner;
        (0, 0)
    };
    filestore_core::naming::init_root(&meta, uid, gid, SystemClock.now()).map_err(|e| e.to_string())
}

fn open_meta(db: &Option<PathBuf>, must_exist: bool) -> Result<Arc<Meta>, Failure> {
    let path = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    if must_exist && !path.exists() {
        return Err(format!("{} 不存在，先用 fs create 创建", path.display()));
    }
    Ok(Arc::new(Meta::open(path).map_err(|e| e.to_string())?))
}

/// 守护进程（serve、mount）运行期间持有的锁：同一个元数据库只能有一个守护进程，
/// 其他命令靠它判断能不能改动文件和目录。放在元数据库旁边的一个小文件里。
struct DaemonLock(#[allow(dead_code)] std::fs::File);

fn daemon_lock_path(db: &std::path::Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".daemon");
    PathBuf::from(name)
}

const DAEMON_RUNNING: &str = "serve 或 mount 正在使用这个元数据库，现在不能从命令行改动文件和目录\
    （会和它内存里的状态冲突）。请通过它的网页界面或 WebDAV 操作，或先停止它；查看类的命令不受影响。";

impl DaemonLock {
    fn acquire(db: &std::path::Path) -> Result<Self, Failure> {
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
    fn hold_while_modifying(db: &std::path::Path) -> Result<Option<std::fs::File>, Failure> {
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
fn modifies_files(c: &Command) -> bool {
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

struct Daemon {
    _lock: DaemonLock,
    listener: remote::Listener,
    mounts: Arc<mounts::Mounts>,
    fs: Arc<filestore_core::naming::Fs>,
    maintainer: filestore_core::maintenance::Maintainer,
    web: Option<filestore_web::Server>,
}

impl Daemon {
    fn stop(self) {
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
fn start_daemon(o: Opened, web: Option<&str>) -> Result<Daemon, Failure> {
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

struct Opened {
    /// 元数据库文件的路径。
    db_path: PathBuf,
    meta: Arc<Meta>,
    layer: Arc<DataLayer>,
    attached: locations::Attached,
    live: Arc<locations::LiveLocations>,
}

/// 一个命令对存储位置的需求。存储位置同一时刻只能被一个实例（运行中的 serve 或 mount，
/// 或一次命令）独占，所以只在需要时才去接入。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    /// 只读写元数据：不接入存储位置，和运行中的 serve、mount 互不影响。
    Nothing,
    /// 要读写文件内容：位置被别的实例占用时报错，不带着残缺的视图继续。
    Data,
    /// 只报告状态：被占用的位置如实显示，不算错误。
    Report,
}

fn open_layer(db: &Option<PathBuf>, need: Need) -> Result<DataLayer, Failure> {
    let o = open_all(db, need)?;
    drop(o.live);
    Arc::try_unwrap(o.layer).map_err(|_| "内部错误：数据层仍被引用".to_string())
}

fn open_all(db: &Option<PathBuf>, need: Need) -> Result<Opened, Failure> {
    let meta = open_meta(db, true)?;
    let mut attached = if need == Need::Nothing {
        locations::Attached {
            stores: Vec::new(),
            managed: Vec::new(),
            problems: Vec::new(),
        }
    } else {
        locations::attach_all(&meta, &builtin_drivers()).map_err(|e| e.to_string())?
    };
    if need == Need::Data {
        if let Some((name, _)) = attached
            .problems
            .iter()
            .find(|(_, r)| r.contains(filestore_core::storage::BUSY))
        {
            return Err(format!(
                "存储位置 {name} 正被另一个 filestore 实例使用（可能是运行中的 serve 或 mount）。\n\
                 请通过它的网页界面或 WebDAV 操作，或先停止它；只查看目录和属性的命令不受影响。"
            ));
        }
        for (name, reason) in &attached.problems {
            eprintln!("警告：存储位置 {name} 没有接入：{reason}");
        }
    }
    let live = Arc::new(locations::LiveLocations::new(meta.clone(), &attached));
    // 数据层要拿走存储位置，管理句柄留在 `attached` 里供后台探测用。
    let stores = std::mem::take(&mut attached.stores);
    let layer = DataLayer::new(
        meta.clone(),
        stores,
        Arc::new(SystemClock),
        Options::default(),
    )
    .map_err(|e| e.to_string())?
    .with_policy(Arc::new(StoredPolicy(meta.clone())))
    .with_locations(live.clone());
    Ok(Opened {
        db_path: db.clone().unwrap_or_default(),
        meta,
        layer: Arc::new(layer),
        attached,
        live,
    })
}

fn print_locations(o: &Opened) {
    for (_, m) in &o.attached.managed {
        m.probe();
    }
    use filestore_core::placement::Locations;
    for l in o.live.locations() {
        let h = o
            .attached
            .managed
            .iter()
            .find(|(id, _)| *id == l.id)
            .map(|(_, m)| m.health());
        let space = h.as_ref().map(|h| h.space()).unwrap_or((None, None));
        println!(
            "{}  {}  {}  总 {}  可用 {}{}",
            l.name,
            if l.observed == filestore_core::placement::Observed::Online {
                "在线"
            } else {
                "离线"
            },
            locations::intent_name(l.intent),
            space.0.map_or("未知".into(), |v| v.to_string()),
            space.1.map_or("未知".into(), |v| v.to_string()),
            h.and_then(|h| h.last_error())
                .map(|e| format!("  最近错误：{e}"))
                .unwrap_or_default()
        );
    }
    for (name, reason) in &o.attached.problems {
        if reason.contains(filestore_core::storage::BUSY) {
            println!("{name}  正被另一个实例使用（serve 或 mount 正在运行？），这里看不到它的状态");
        } else {
            println!("{name}  没有接入：{reason}");
        }
    }
}

fn blob_id(s: &str) -> Result<BlobId, Failure> {
    BlobId::parse(s).ok_or_else(|| format!("不是有效的 blob id：{s}"))
}

/// 常驻进程在运行时，返回它的连接信息。靠 `.daemon` 锁判断有没有，连接信息只是线索。
fn running_daemon(db: &std::path::Path) -> Result<Option<remote::Endpoint>, Failure> {
    if !db.exists() {
        return Ok(None);
    }
    let Ok(f) = std::fs::File::open(daemon_lock_path(db)) else {
        return Ok(None);
    };
    match f.try_lock_shared() {
        Ok(()) => {
            let _ = f.unlock();
            return Ok(None);
        }
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(_)) => return Ok(None),
    }
    // 常驻进程刚启动时连接信息可能还没写好，等一会儿。
    for _ in 0..30 {
        if let Some(ep) = remote::read_endpoint(db) {
            return Ok(Some(ep));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("serve 或 mount 正在使用这个元数据库，但找不到它的命令行接口（它可能是旧版本）".into())
}

/// 把文件或 blob 命令转给运行中的常驻进程执行。
fn forward(command: &Command, ep: &remote::Endpoint) -> Result<(), Failure> {
    // 挂载点要换成绝对路径：常驻进程的当前目录和这里不一样。
    let abs = |p: &PathBuf| {
        std::path::absolute(p)
            .map(|x| x.display().to_string())
            .map_err(|e| e.to_string())
    };
    let args: Vec<String> = match command {
        Command::Mount {
            mountpoint,
            allow_other,
            subtree,
            read_only,
            ..
        } => {
            let mut v = vec![
                "mount".to_string(),
                abs(mountpoint)?,
                "--subtree".into(),
                subtree.clone(),
            ];
            if *allow_other {
                v.push("--allow-other".into());
            }
            if *read_only {
                v.push("--read-only".into());
            }
            v
        }
        Command::Umount { mountpoint } => vec!["umount".to_string(), abs(mountpoint)?],
        Command::Mounts => vec!["mounts".to_string()],
        _ => std::env::args().skip(1).collect(),
    };
    let open = |p: &PathBuf| std::fs::File::open(p).map_err(|x| format!("{}：{x}", p.display()));
    let mut local_file;
    let mut stdin_handle;
    let stdin: Option<&mut dyn Read> = match command {
        Command::File(files::FileCommand::Put { file, .. })
        | Command::Blob(BlobCommand::Write { file, .. }) => match file {
            Some(p) => {
                local_file = open(p)?;
                Some(&mut local_file)
            }
            None => {
                stdin_handle = std::io::stdin();
                Some(&mut stdin_handle)
            }
        },
        _ => None,
    };
    let mut out_file;
    let mut out_std;
    let out: &mut dyn Write = match command {
        Command::Blob(BlobCommand::Read { out: Some(p), .. }) => {
            out_file = std::fs::File::create(p).map_err(|x| format!("{}：{x}", p.display()))?;
            &mut out_file
        }
        _ => {
            out_std = std::io::stdout().lock();
            &mut out_std
        }
    };
    remote::call(ep, &args, stdin, out)?;
    out.flush().map_err(|e| e.to_string())
}

fn run(cli: Cli) -> Result<(), Failure> {
    if matches!(
        cli.command,
        Command::File(_)
            | Command::Blob(_)
            | Command::Mount { .. }
            | Command::Umount { .. }
            | Command::Mounts
    ) && let Some(db) = &cli.db
        && let Some(ep) = running_daemon(db)?
    {
        if let Command::Mount { web: Some(_), .. } = &cli.command {
            return Err("服务已经在运行，网页界面请用它自己的地址".into());
        }
        return forward(&cli.command, &ep);
    }
    if matches!(cli.command, Command::Umount { .. } | Command::Mounts) {
        return Err("没有运行中的 serve 或 mount".into());
    }
    let _guard = match &cli.db {
        Some(db) if modifies_files(&cli.command) => DaemonLock::hold_while_modifying(db)?,
        _ => None,
    };
    match cli.command {
        Command::Fs(FsCommand::Create { tile_size }) => {
            if tile_size == 0 {
                return Err("tile 大小必须大于零".into());
            }
            create_fs(
                cli.db
                    .as_ref()
                    .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?,
                tile_size,
            )?;
            println!("已创建，tile 大小 {tile_size} 字节");
        }
        Command::Fs(FsCommand::Info) => {
            let meta = open_meta(&cli.db, true)?;
            let tile = meta.tile_size().map_err(|e| e.to_string())?;
            let locs = locations::list(&meta).map_err(|e| e.to_string())?;
            println!(
                "tile 大小：{}",
                tile.map_or("未初始化".to_string(), |t| t.to_string())
            );
            println!("存储位置：{} 个", locs.len());
            let p = policy_store::get(&meta).map_err(|e| e.to_string())?;
            for r in &p.durable {
                println!(
                    "策略：{:?} 份，分散于 {}",
                    r.count,
                    r.spread.as_deref().unwrap_or("（不限）")
                );
            }
        }
        Command::Location(LocationCommand::Add {
            name,
            driver,
            config,
        }) => {
            let meta = open_meta(&cli.db, true)?;
            let mut cfg = Config::new();
            for item in config {
                let (k, v) = item
                    .split_once('=')
                    .ok_or(format!("配置项要写成 键=值：{item}"))?;
                cfg = cfg.with(k, v);
            }
            let rec = locations::add(&meta, &builtin_drivers(), &SystemClock, &name, &driver, cfg)
                .map_err(|e| e.to_string())?;
            println!("{} {}", rec.id, rec.name);
        }
        Command::Location(LocationCommand::List) => {
            let meta = open_meta(&cli.db, true)?;
            for r in locations::list(&meta).map_err(|e| e.to_string())? {
                let tags: Vec<String> = r.tags.iter().map(|(k, v)| format!("{k}={v}")).collect();
                println!(
                    "{}  {}  {}  {}  [{}]",
                    r.id,
                    r.name,
                    r.driver,
                    locations::intent_name(r.intent),
                    tags.join(",")
                );
            }
        }
        Command::Location(LocationCommand::Status) => {
            let o = open_all(&cli.db, Need::Report)?;
            print_locations(&o);
        }
        Command::Location(LocationCommand::Usage { name }) => {
            let meta = open_meta(&cli.db, true)?;
            let o = locations::occupancy(&meta, &name).map_err(|e| e.to_string())?;
            println!(
                "副本 {}，其中只有这一份的 object {}（{} 字节），等待删除的文件 {}",
                o.replicas, o.only_copy, o.only_copy_bytes, o.pending_deletes
            );
        }
        Command::Location(LocationCommand::Remove { name, force }) => {
            let meta = open_meta(&cli.db, true)?;
            let lost = locations::remove(&meta, &name, force).map_err(|e| e.to_string())?;
            if lost > 0 {
                println!("已移除 {name}；有 {lost} 个 object 只在这里有副本，它们的数据现在读不到");
            } else {
                println!("已移除 {name}");
            }
        }
        Command::Location(LocationCommand::Rename { name, new_name }) => {
            let meta = open_meta(&cli.db, true)?;
            locations::rename(&meta, &name, &new_name).map_err(|e| e.to_string())?;
            println!("{name} 已改名为 {new_name}");
        }
        Command::Location(LocationCommand::Set {
            name,
            tags,
            clear_tags,
            intent,
        }) => {
            let meta = open_meta(&cli.db, true)?;
            if clear_tags || !tags.is_empty() {
                let mut map = filestore_core::placement::Tags::new();
                for t in tags {
                    let (k, v) = t.split_once('=').ok_or(format!("标签要写成 键=值：{t}"))?;
                    map.insert(k.to_string(), v.to_string());
                }
                locations::set_tags(&meta, &name, &map).map_err(|e| e.to_string())?;
            }
            if let Some(i) = intent {
                let i: Intent = locations::parse_intent(&i)
                    .ok_or("意图只能是 enabled、read-only、offline、draining")?;
                locations::set_intent(&meta, &name, i).map_err(|e| e.to_string())?;
            }
        }
        Command::Metadata(MetadataCommand::Path) => {
            let path = cli
                .db
                .as_ref()
                .ok_or("没有可用的默认位置，请用 --db 指定")?;
            println!("{}", path.display());
        }
        Command::Metadata(MetadataCommand::Verify { file }) => {
            let path = file
                .or_else(|| cli.db.clone())
                .ok_or("请指定要检查的文件，或用 --db 指定元数据库")?;
            if !path.exists() {
                return Err(format!("{} 不存在", path.display()));
            }
            Meta::verify(&path).map_err(|e| format!("{}：{e}", path.display()))?;
            println!("{} 完整", path.display());
        }
        Command::Metadata(MetadataCommand::Backup { dest }) => {
            let meta = open_meta(&cli.db, true)?;
            meta.backup_to(&dest).map_err(|e| e.to_string())?;
            println!(
                "已把元数据库备份到 {}（只有文件名、目录和位置记录，不含文件内容）",
                dest.display()
            );
        }
        Command::Metadata(MetadataCommand::Restore { source }) => {
            let target = cli
                .db
                .as_ref()
                .ok_or("请用 --db 指定要恢复成的元数据库路径")?;
            if target.exists() {
                return Err(format!("{} 已存在，不覆盖", target.display()));
            }
            Meta::verify(&source).map_err(|e| format!("{}：{e}", source.display()))?;
            let src = Meta::open(&source).map_err(|e| e.to_string())?;
            src.backup_to(target).map_err(|e| e.to_string())?;
            println!("已从 {} 恢复到 {}", source.display(), target.display());
        }
        Command::Fs(FsCommand::Policy {
            copies,
            read_cache,
            write_cache,
            cache_ttl,
            spread,
        }) => {
            let meta = open_meta(&cli.db, true)?;
            if copies.is_none()
                && read_cache.is_none()
                && write_cache.is_none()
                && cache_ttl.is_none()
                && spread.is_none()
            {
                println!(
                    "{}",
                    policy_store::describe(&meta).map_err(|e| e.to_string())?
                );
                return Ok(());
            }
            if let Some(copies) = copies {
                policy_store::set(&meta, copies, spread.as_deref()).map_err(|e| e.to_string())?;
            }
            policy_store::set_cache(
                &meta,
                read_cache.as_deref(),
                write_cache.as_deref(),
                cache_ttl,
            )
            .map_err(|e| e.to_string())?;
        }
        Command::Serve { listen } => {
            // 退出信号和“文件系统已创建”走同一个通道。
            enum Msg {
                Stop,
                Created,
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let stop = tx.clone();
            ctrlc::set_handler(move || {
                let _ = stop.send(Msg::Stop);
            })
            .map_err(|e| e.to_string())?;
            // 数据库还不存在：先只提供一个创建页面，创建完成后换成正常的服务。
            let mut db = cli.db.clone();
            if let Some(path) = db.clone().filter(|p| !p.exists()) {
                let created = tx.clone();
                let chosen = Arc::new(std::sync::Mutex::new(path.clone()));
                let result = chosen.clone();
                let default = path.clone();
                let setup = filestore_web::serve_setup(
                    &listen,
                    path.display().to_string(),
                    Arc::new(move |tile, custom| {
                        let target = match custom {
                            Some(p) => {
                                let p = PathBuf::from(p);
                                if !p.is_absolute() {
                                    return Err("路径要写成绝对路径".into());
                                }
                                p
                            }
                            None => default.clone(),
                        };
                        create_fs(&target, tile)?;
                        *result.lock().unwrap() = target;
                        let _ = created.send(Msg::Created);
                        Ok(())
                    }),
                )
                .map_err(|e| e.to_string())?;
                eprintln!(
                    "还没有文件系统 {}：请在浏览器打开 http://{}/ 创建",
                    path.display(),
                    setup.addr
                );
                match rx.recv() {
                    Ok(Msg::Created) => setup.stop(),
                    _ => return Ok(()),
                }
                db = Some(chosen.lock().unwrap().clone());
            }
            let daemon = start_daemon(open_all(&db, Need::Data)?, Some(&listen))?;
            let _ = rx.recv();
            daemon.fs.flush_all();
            daemon.stop();
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            all(windows, feature = "winfsp")
        )))]
        Command::Mount { .. } => {
            return Err("这个版本不带挂载；用 serve 启动后，在系统里连接 WebDAV 地址（/dav/）。Windows 上要挂载需要安装 WinFsp 并使用带 winfsp 特性的版本".into());
        }
        #[cfg(all(windows, feature = "winfsp"))]
        Command::Mount {
            mountpoint, web, ..
        } => {
            filestore_winfsp::init().map_err(|e| format!("{e}；请先安装 WinFsp"))?;
            let daemon = start_daemon(open_all(&cli.db, Need::Data)?, web.as_deref())?;
            // 挂载点写盘符（如 Z:）或一个不存在的目录。
            let mounted = filestore_winfsp::mount(daemon.fs.clone(), mountpoint.to_str())?;
            let (tx, rx) = std::sync::mpsc::channel();
            ctrlc::set_handler(move || {
                let _ = tx.send(());
            })
            .map_err(|e| e.to_string())?;
            println!("已挂载，Ctrl-C 卸载");
            let _ = rx.recv();
            mounted.stop();
            daemon.stop();
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        Command::Mount {
            mountpoint,
            allow_other,
            web,
            subtree,
            read_only,
        } => {
            let daemon = start_daemon(open_all(&cli.db, Need::Data)?, web.as_deref())?;
            if let Err(e) = daemon
                .mounts
                .mount(&mountpoint, &subtree, read_only, allow_other)
            {
                daemon.stop();
                return Err(e);
            }
            let (tx, rx) = std::sync::mpsc::channel();
            ctrlc::set_handler(move || {
                let _ = tx.send(());
            })
            .map_err(|e| e.to_string())?;
            eprintln!("已挂载 {}，Ctrl-C 卸载", mountpoint.display());
            // Ctrl-C，或者用户在外面把它卸载了，都结束。
            loop {
                match rx.recv_timeout(std::time::Duration::from_secs(1)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                        if !daemon.mounts.list().is_empty() => {}
                    _ => break,
                }
            }
            daemon.stop();
        }
        // 上面已经处理：有常驻进程就转给它，没有就报错。
        Command::Umount { .. } | Command::Mounts => unreachable!(),
        Command::File(cmd) => {
            // 只有读写文件内容的命令才需要存储位置；ls、stat、mkdir、rm 等只动元数据。
            let need = if matches!(
                cmd,
                files::FileCommand::Put { .. }
                    | files::FileCommand::Cat { .. }
                    | files::FileCommand::Truncate { .. }
            ) {
                Need::Data
            } else {
                Need::Nothing
            };
            let o = open_all(&cli.db, need)?;
            let fs = filestore_core::naming::Fs::new(o.meta, o.layer, Arc::new(SystemClock))
                .map_err(|e| e.to_string())?;
            files::run(
                &fs,
                cmd,
                &mut files::Io {
                    stdin: &mut std::io::stdin(),
                    out: &mut std::io::stdout().lock(),
                },
            )?;
        }
        Command::Blob(cmd) => {
            let need = match cmd {
                BlobCommand::Read { .. }
                | BlobCommand::Write { .. }
                | BlobCommand::Truncate { .. } => Need::Data,
                _ => Need::Nothing,
            };
            let layer = open_layer(&cli.db, need)?;
            blob(
                &layer,
                cmd,
                &mut files::Io {
                    stdin: &mut std::io::stdin(),
                    out: &mut std::io::stdout().lock(),
                },
            )?;
        }
        Command::Maintain(MaintainCommand::Status) => {
            let o = open_all(&cli.db, Need::Report)?;
            println!("存储位置：");
            print_locations(&o);
            let copies = policy_store::get(&o.meta)
                .ok()
                .and_then(|p| p.durable.first().map(|r| r.count))
                .map_or(1, |c| match c {
                    filestore_core::placement::Count::N(n) => n,
                    _ => 1,
                });
            let v = locations::overview(&o.meta, copies).map_err(|e| e.to_string())?;
            let (total, free) = o.layer.capacity();
            println!(
                "\n策略：{}",
                policy_store::describe(&o.meta).map_err(|e| e.to_string())?
            );
            println!(
                "数据：{} 个 object，{} 字节；可用空间 {free} / {total} 字节",
                v.objects, v.object_bytes
            );
            let mut todo = Vec::new();
            if v.under_replicated > 0 {
                todo.push(format!(
                    "{} 个 object 的副本不足：运行 maintain reconcile（存储位置都在线时才补得了）",
                    v.under_replicated
                ));
            }
            if v.cache_only > 0 {
                todo.push(format!(
                    "{} 个 object 只在缓存位置里，还没有持久副本：运行 maintain reconcile",
                    v.cache_only
                ));
            }
            if v.pending_deletes > 0 {
                todo.push(format!(
                    "{} 个文件等待物理删除：到期后运行 maintain reclaim，或让 serve 自动回收",
                    v.pending_deletes
                ));
            }
            if todo.is_empty() {
                println!("没有待处理的事。");
            } else {
                println!("待处理：");
                for t in todo {
                    println!("  - {t}");
                }
            }
        }
        Command::Maintain(MaintainCommand::Reclaim) => {
            let layer = open_layer(&cli.db, Need::Data)?;
            let n = layer.reclaim().map_err(|e| e.to_string())?;
            println!("已回收 {n} 个 object");
        }
        Command::Maintain(MaintainCommand::Check { repair }) => {
            let layer = open_layer(&cli.db, Need::Data)?;
            let r = layer.check(repair).map_err(|e| e.to_string())?;
            println!(
                "核对 {} 份副本：丢失 {}，损坏 {}，无法核对 {}，数据已丢失的 object {}，已移除记录 {}",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unreachable,
                r.lost.len(),
                r.repaired
            );
            for (o, l) in r.missing.iter().chain(r.corrupt.iter()) {
                println!("  有问题的副本：object {o} 存储位置 {l}");
            }
            for o in &r.lost {
                println!("  已丢失：object {o}");
            }
            if !r.lost.is_empty() {
                return Err("有 object 的所有副本都已丢失".into());
            }
        }
        Command::Maintain(MaintainCommand::Reconcile) => {
            let layer = open_layer(&cli.db, Need::Data)?;
            let r = layer.reconcile().map_err(|e| e.to_string())?;
            println!(
                "检查 {} 个 object：复制 {}，移除多余 {}，未满足 {}，出错 {}",
                r.checked, r.copied, r.removed, r.unsatisfied, r.failed
            );
        }
    }
    Ok(())
}

fn blob(layer: &DataLayer, cmd: BlobCommand, io: &mut files::Io) -> Result<(), Failure> {
    use files::outln;
    let e = |e: filestore_core::data::DataError| e.to_string();
    match cmd {
        BlobCommand::Create => outln!(io, "{}", layer.create().map_err(e)?),
        BlobCommand::List => {
            for id in layer.list().map_err(e)? {
                outln!(io, "{id}");
            }
        }
        BlobCommand::Length { id } => outln!(io, "{}", layer.length(blob_id(&id)?).map_err(e)?),
        BlobCommand::Read {
            id,
            offset,
            length,
            out,
        } => {
            let id = blob_id(&id)?;
            let total = layer.length(id).map_err(e)?;
            let len = length.unwrap_or_else(|| total.saturating_sub(offset));
            let data = layer.read_at(id, offset, len).map_err(e)?;
            match out {
                Some(p) => {
                    std::fs::write(&p, &data).map_err(|x| format!("{}：{x}", p.display()))?
                }
                None => io.out.write_all(&data).map_err(|x| x.to_string())?,
            }
        }
        BlobCommand::Write { id, offset, file } => {
            let id = blob_id(&id)?;
            let mut data = Vec::new();
            match file {
                Some(p) => data = std::fs::read(&p).map_err(|x| format!("{}：{x}", p.display()))?,
                None => {
                    io.stdin.read_to_end(&mut data).map_err(|x| x.to_string())?;
                }
            }
            layer.write_at(id, offset, &data).map_err(e)?;
            layer.flush(id).map_err(e)?;
            outln!(io, "已写入 {} 字节", data.len());
        }
        BlobCommand::Truncate { id, length } => {
            layer.truncate(blob_id(&id)?, length).map_err(e)?;
        }
        BlobCommand::Delete { id } => {
            layer.delete(blob_id(&id)?).map_err(e)?;
        }
    }
    Ok(())
}

/// 没有用 `--db` 或环境变量指定时的元数据库位置：各平台放应用数据的目录。
fn default_db_path() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    let dir = var("APPDATA").map(|d| d.join("FileStore"));
    #[cfg(target_os = "macos")]
    let dir = var("HOME").map(|h| h.join("Library/Application Support/FileStore"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let dir = var("XDG_DATA_HOME")
        .filter(|d| d.is_absolute())
        .or_else(|| var("HOME").map(|h| h.join(".local/share")))
        .map(|d| d.join("filestore"));
    dir.map(|d| d.join("fs.db"))
}

fn main() -> ExitCode {
    let mut cli = Cli::parse();
    if cli.db.is_none() {
        cli.db = default_db_path();
    }
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("错误：{msg}");
            ExitCode::FAILURE
        }
    }
}
