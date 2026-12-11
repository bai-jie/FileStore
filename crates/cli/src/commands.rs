//! 各条命令的执行：打开需要的部分，调用核心库，打印结果。

use std::path::PathBuf;
use std::sync::Arc;

use filestore_core::clock::SystemClock;
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::placement::Intent;
use filestore_core::policy_store;
use filestore_core::storage::{Config, builtin_drivers};

use crate::cli::*;
use crate::client::{forward, running_daemon};
use crate::daemon::{DaemonLock, modifies_files};
use crate::open::*;
use crate::{blob, files, serve};

pub(crate) fn run(cli: Cli) -> Result<(), Failure> {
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
    let db = &cli.db;
    match cli.command {
        Command::Fs(c) => fs(db, c),
        Command::Location(c) => location(db, c),
        Command::Metadata(c) => metadata(db, c),
        Command::Maintain(c) => maintain(db, c),
        Command::File(c) => file(db, c),
        Command::Blob(c) => blob_command(db, c),
        Command::Serve { listen } => serve::serve(db, listen),
        Command::Mount {
            mountpoint,
            allow_other,
            web,
            subtree,
            read_only,
        } => serve::mount(db, mountpoint, allow_other, web, subtree, read_only),
        // 上面已经处理：有常驻进程就转给它，没有就报错。
        Command::Umount { .. } | Command::Mounts => unreachable!(),
    }
}

pub(crate) fn fs(db: &Option<PathBuf>, cmd: FsCommand) -> Result<(), Failure> {
    match cmd {
        FsCommand::Create { tile_size } => {
            if tile_size == 0 {
                return Err("tile 大小必须大于零".into());
            }
            create_fs(
                db.as_ref()
                    .ok_or("请用 --db 或环境变量 FILESTORE_DB 指定元数据库")?,
                tile_size,
            )?;
            println!("已创建，tile 大小 {tile_size} 字节");
        }
        FsCommand::Info => {
            let meta = open_meta(db, true)?;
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
        FsCommand::Policy {
            copies,
            read_cache,
            write_cache,
            cache_ttl,
            spread,
        } => {
            let meta = open_meta(db, true)?;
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
    }
    Ok(())
}

pub(crate) fn location(db: &Option<PathBuf>, cmd: LocationCommand) -> Result<(), Failure> {
    match cmd {
        LocationCommand::Add {
            name,
            driver,
            config,
        } => {
            let meta = open_meta(db, true)?;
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
        LocationCommand::List => {
            let meta = open_meta(db, true)?;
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
        LocationCommand::Status => {
            let o = open_all(db, Need::Report)?;
            print_locations(&o);
        }
        LocationCommand::Usage { name } => {
            let meta = open_meta(db, true)?;
            let o = locations::occupancy(&meta, &name).map_err(|e| e.to_string())?;
            println!(
                "副本 {}，其中只有这一份的 object {}（{} 字节），等待删除的文件 {}",
                o.replicas, o.only_copy, o.only_copy_bytes, o.pending_deletes
            );
        }
        LocationCommand::Remove { name, force } => {
            let meta = open_meta(db, true)?;
            let lost = locations::remove(&meta, &name, force).map_err(|e| e.to_string())?;
            if lost > 0 {
                println!("已移除 {name}；有 {lost} 个 object 只在这里有副本，它们的数据现在读不到");
            } else {
                println!("已移除 {name}");
            }
        }
        LocationCommand::Rename { name, new_name } => {
            let meta = open_meta(db, true)?;
            locations::rename(&meta, &name, &new_name).map_err(|e| e.to_string())?;
            println!("{name} 已改名为 {new_name}");
        }
        LocationCommand::Set {
            name,
            tags,
            clear_tags,
            intent,
        } => {
            let meta = open_meta(db, true)?;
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
    }
    Ok(())
}

pub(crate) fn metadata(db: &Option<PathBuf>, cmd: MetadataCommand) -> Result<(), Failure> {
    match cmd {
        MetadataCommand::Path => {
            let path = db.as_ref().ok_or("没有可用的默认位置，请用 --db 指定")?;
            println!("{}", path.display());
        }
        MetadataCommand::Verify { file } => {
            let path = file
                .or_else(|| db.clone())
                .ok_or("请指定要检查的文件，或用 --db 指定元数据库")?;
            if !path.exists() {
                return Err(format!("{} 不存在", path.display()));
            }
            Meta::verify(&path).map_err(|e| format!("{}：{e}", path.display()))?;
            println!("{} 完整", path.display());
        }
        MetadataCommand::Backup { dest } => {
            let meta = open_meta(db, true)?;
            meta.backup_to(&dest).map_err(|e| e.to_string())?;
            println!(
                "已把元数据库备份到 {}（只有文件名、目录和位置记录，不含文件内容）",
                dest.display()
            );
        }
        MetadataCommand::Restore { source } => {
            let target = db.as_ref().ok_or("请用 --db 指定要恢复成的元数据库路径")?;
            if target.exists() {
                return Err(format!("{} 已存在，不覆盖", target.display()));
            }
            Meta::verify(&source).map_err(|e| format!("{}：{e}", source.display()))?;
            let src = Meta::open(&source).map_err(|e| e.to_string())?;
            src.backup_to(target).map_err(|e| e.to_string())?;
            println!("已从 {} 恢复到 {}", source.display(), target.display());
        }
    }
    Ok(())
}

pub(crate) fn maintain(db: &Option<PathBuf>, cmd: MaintainCommand) -> Result<(), Failure> {
    match cmd {
        MaintainCommand::Status => {
            let o = open_all(db, Need::Report)?;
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
        MaintainCommand::Reclaim => {
            let layer = open_layer(db, Need::Data)?;
            let n = layer.reclaim().map_err(|e| e.to_string())?;
            println!("已回收 {n} 个 object");
        }
        MaintainCommand::Check { repair } => {
            let layer = open_layer(db, Need::Data)?;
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
        MaintainCommand::Reconcile => {
            let layer = open_layer(db, Need::Data)?;
            let r = layer.reconcile().map_err(|e| e.to_string())?;
            println!(
                "检查 {} 个 object：复制 {}，移除多余 {}，未满足 {}，出错 {}",
                r.checked, r.copied, r.removed, r.unsatisfied, r.failed
            );
        }
    }
    Ok(())
}

pub(crate) fn file(db: &Option<PathBuf>, cmd: files::FileCommand) -> Result<(), Failure> {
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
    let o = open_all(db, need)?;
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
    Ok(())
}

pub(crate) fn blob_command(db: &Option<PathBuf>, cmd: BlobCommand) -> Result<(), Failure> {
    let need = match cmd {
        BlobCommand::Read { .. } | BlobCommand::Write { .. } | BlobCommand::Truncate { .. } => {
            Need::Data
        }
        _ => Need::Nothing,
    };
    let layer = open_layer(db, need)?;
    blob::blob(
        &layer,
        cmd,
        &mut files::Io {
            stdin: &mut std::io::stdin(),
            out: &mut std::io::stdout().lock(),
        },
    )?;
    Ok(())
}
