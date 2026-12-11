//! 命令行的定义：全局选项和各层子命令。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::files;

const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Parser)]
#[command(name = "filestore", about = "多存储位置的虚拟文件存储")]
pub struct Cli {
    /// 元数据库的路径，也就是文件系统的标识；不指定时用各平台的默认位置
    #[arg(long, env = "FILESTORE_DB", global = true)]
    pub db: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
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
pub enum FsCommand {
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
pub enum MetadataCommand {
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
pub enum LocationCommand {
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
pub enum BlobCommand {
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
pub enum MaintainCommand {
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

pub type Failure = String;
