//! 打开元数据库和存储位置：命令按需要接入，以及默认的元数据库位置。

use std::path::PathBuf;
use std::sync::Arc;

use crate::cli::Failure;

use filestore_core::clock::{Clock, SystemClock};
use filestore_core::data::{DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::policy_store::StoredPolicy;
use filestore_core::storage::builtin_drivers;

/// 新建元数据库并定下 tile 大小，根目录属于当前用户（元数据库文件的属主）。
pub(crate) fn create_fs(db: &std::path::Path, tile_size: u64) -> Result<(), Failure> {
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

pub(crate) fn open_meta(db: &Option<PathBuf>, must_exist: bool) -> Result<Arc<Meta>, Failure> {
    let path = db
        .as_ref()
        .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?;
    if must_exist && !path.exists() {
        return Err(format!("{} 不存在，先用 fs create 创建", path.display()));
    }
    Ok(Arc::new(Meta::open(path).map_err(|e| e.to_string())?))
}

pub(crate) struct Opened {
    /// 元数据库文件的路径。
    pub(crate) db_path: PathBuf,
    pub(crate) meta: Arc<Meta>,
    pub(crate) layer: Arc<DataLayer>,
    pub(crate) attached: locations::Attached,
    pub(crate) live: Arc<locations::LiveLocations>,
}

/// 一个命令对存储位置的需求。存储位置同一时刻只能被一个实例（运行中的 serve 或 mount，
/// 或一次命令）独占，所以只在需要时才去接入。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    /// 只读写元数据：不接入存储位置，和运行中的 serve、mount 互不影响。
    Nothing,
    /// 要读写文件内容：位置被别的实例占用时报错，不带着残缺的视图继续。
    Data,
    /// 只报告状态：被占用的位置如实显示，不算错误。
    Report,
}

pub(crate) fn open_layer(db: &Option<PathBuf>, need: Need) -> Result<DataLayer, Failure> {
    let o = open_all(db, need)?;
    drop(o.live);
    Arc::try_unwrap(o.layer).map_err(|_| "内部错误：数据层仍被引用".to_string())
}

pub(crate) fn open_all(db: &Option<PathBuf>, need: Need) -> Result<Opened, Failure> {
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

pub(crate) fn print_locations(o: &Opened) {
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

/// 没有用 `--db` 或环境变量指定时的元数据库位置：各平台放应用数据的目录。
pub(crate) fn default_db_path() -> Option<PathBuf> {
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
