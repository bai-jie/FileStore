//! 命令行：只调用核心库，不含逻辑。
//!
//! 每条命令直接打开元数据库执行（没有守护进程），退出时一切已经落盘。

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

mod files;

use clap::{Parser, Subcommand};
use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{BlobId, DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::{Intent, Locations};
use filestore_core::policy_store::{self, StoredPolicy};
use filestore_core::storage::{Config, builtin_drivers};

const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Parser)]
#[command(name = "filestore", about = "多存储位置的虚拟文件存储")]
struct Cli {
    /// 元数据库的路径，也就是文件系统的标识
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
    /// blob（字节串）
    #[command(subcommand)]
    Blob(BlobCommand),
    /// 维护
    #[command(subcommand)]
    Maintain(MaintainCommand),
    /// 把文件系统挂载到一个目录，前台运行，Ctrl-C 或 fusermount3 -u 卸载
    Mount {
        mountpoint: PathBuf,
        /// 允许其他用户访问（需要 /etc/fuse.conf 启用 user_allow_other，超级用户除外）
        #[arg(long)]
        allow_other: bool,
    },
    /// 文件和目录
    #[command(flatten)]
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
    /// 设置放置策略：每个 object 存几份
    Policy {
        #[arg(long)]
        copies: usize,
        /// 分散条件：标签取值相同的存储位置至多放一份，例如 disk
        #[arg(long)]
        spread: Option<String>,
    },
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

fn open_meta(db: &Option<PathBuf>, must_exist: bool) -> Result<Arc<Meta>, Failure> {
    let path = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    if must_exist && !path.exists() {
        return Err(format!("{} 不存在，先用 fs create 创建", path.display()));
    }
    Ok(Arc::new(Meta::open(path).map_err(|e| e.to_string())?))
}

fn open_layer(db: &Option<PathBuf>) -> Result<DataLayer, Failure> {
    open_all(db).map(|(_, l)| l)
}

fn open_all(db: &Option<PathBuf>) -> Result<(Arc<Meta>, DataLayer), Failure> {
    let meta = open_meta(db, true)?;
    let attached = locations::attach_all(&meta, &builtin_drivers()).map_err(|e| e.to_string())?;
    for (name, reason) in &attached.problems {
        eprintln!("警告：存储位置 {name} 没有接入：{reason}");
    }
    let view = locations::view(&meta, &attached).map_err(|e| e.to_string())?;
    let layer = DataLayer::new(
        meta.clone(),
        attached.stores,
        Arc::new(SystemClock),
        Options::default(),
    )
    .map_err(|e| e.to_string())?
    .with_policy(Arc::new(StoredPolicy(meta.clone())))
    .with_locations(Arc::new(FixedView(view)));
    Ok((meta, layer))
}

/// 这次进程里不会变的位置视图。
struct FixedView(Vec<filestore_core::placement::LocationInfo>);

impl Locations for FixedView {
    fn locations(&self) -> Vec<filestore_core::placement::LocationInfo> {
        self.0.clone()
    }
}

fn blob_id(s: &str) -> Result<BlobId, Failure> {
    BlobId::parse(s).ok_or_else(|| format!("不是有效的 blob id：{s}"))
}

fn run(cli: Cli) -> Result<(), Failure> {
    match cli.command {
        Command::Fs(FsCommand::Create { tile_size }) => {
            if tile_size == 0 {
                return Err("tile 大小必须大于零".into());
            }
            let meta = open_meta(&cli.db, false)?;
            meta.init_tile_size(tile_size).map_err(|e| e.to_string())?;
            // 根目录属于创建文件系统的用户（元数据库文件的属主）。
            let owner = std::fs::metadata(cli.db.as_ref().ok_or("需要 --db")?)
                .map_err(|e| e.to_string())?;
            {
                use std::os::unix::fs::MetadataExt;
                filestore_core::naming::init_root(
                    &meta,
                    owner.uid(),
                    owner.gid(),
                    SystemClock.now(),
                )
                .map_err(|e| e.to_string())?;
            }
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
        Command::Fs(FsCommand::Policy { copies, spread }) => {
            let meta = open_meta(&cli.db, true)?;
            policy_store::set(&meta, copies, spread.as_deref()).map_err(|e| e.to_string())?;
        }
        Command::Mount {
            mountpoint,
            allow_other,
        } => {
            let (meta, layer) = open_all(&cli.db)?;
            let fs = Arc::new(
                filestore_core::naming::Fs::new(meta, Arc::new(layer), Arc::new(SystemClock))
                    .map_err(|e| e.to_string())?,
            );
            // Ctrl-C 和终止信号：请内核卸载，挂载调用随之返回，剩余数据在返回后刷出。
            let target = mountpoint.clone();
            ctrlc::set_handler(move || {
                let _ = std::process::Command::new("fusermount3")
                    .arg("-u")
                    .arg(&target)
                    .status();
            })
            .map_err(|e| e.to_string())?;
            filestore_fuse::mount(fs, &mountpoint, allow_other).map_err(|e| e.to_string())?;
        }
        Command::File(cmd) => {
            let (meta, layer) = open_all(&cli.db)?;
            let fs = filestore_core::naming::Fs::new(meta, Arc::new(layer), Arc::new(SystemClock))
                .map_err(|e| e.to_string())?;
            files::run(&fs, cmd)?;
        }
        Command::Blob(cmd) => {
            let layer = open_layer(&cli.db)?;
            blob(&layer, cmd)?;
        }
        Command::Maintain(MaintainCommand::Reclaim) => {
            let layer = open_layer(&cli.db)?;
            let n = layer.reclaim().map_err(|e| e.to_string())?;
            println!("已回收 {n} 个 object");
        }
        Command::Maintain(MaintainCommand::Check { repair }) => {
            let layer = open_layer(&cli.db)?;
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
            let layer = open_layer(&cli.db)?;
            let r = layer.reconcile().map_err(|e| e.to_string())?;
            println!(
                "检查 {} 个 object：复制 {}，移除多余 {}，未满足 {}，出错 {}",
                r.checked, r.copied, r.removed, r.unsatisfied, r.failed
            );
        }
    }
    Ok(())
}

fn blob(layer: &DataLayer, cmd: BlobCommand) -> Result<(), Failure> {
    let e = |e: filestore_core::data::DataError| e.to_string();
    match cmd {
        BlobCommand::Create => println!("{}", layer.create().map_err(e)?),
        BlobCommand::List => {
            for id in layer.list().map_err(e)? {
                println!("{id}");
            }
        }
        BlobCommand::Length { id } => println!("{}", layer.length(blob_id(&id)?).map_err(e)?),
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
                None => std::io::stdout()
                    .write_all(&data)
                    .map_err(|x| x.to_string())?,
            }
        }
        BlobCommand::Write { id, offset, file } => {
            let id = blob_id(&id)?;
            let mut data = Vec::new();
            match file {
                Some(p) => data = std::fs::read(&p).map_err(|x| format!("{}：{x}", p.display()))?,
                None => {
                    std::io::stdin()
                        .read_to_end(&mut data)
                        .map_err(|x| x.to_string())?;
                }
            }
            layer.write_at(id, offset, &data).map_err(e)?;
            layer.flush(id).map_err(e)?;
            println!("已写入 {} 字节", data.len());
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

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("错误：{msg}");
            ExitCode::FAILURE
        }
    }
}
