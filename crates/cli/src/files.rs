//! 按路径操作文件和目录的命令。路径从根目录起逐级解析成 inode，之后调用命名层。
//!
//! 命令行以超级用户身份操作；跟随符号链接只在路径的中间各级发生，最后一级不跟随。

use std::io::{Read, Write};
use std::path::PathBuf;

use clap::Subcommand;
use filestore_core::naming::{
    Attr, Ctx, Fs, FsError, Ino, Kind, ROOT, RenameFlags, SetAttr, XattrFlag,
};

#[derive(Subcommand)]
pub enum FileCommand {
    /// 列出目录
    Ls {
        #[arg(default_value = "/")]
        path: String,
    },
    /// 创建目录
    Mkdir {
        path: String,
        /// 同时创建缺少的上级目录
        #[arg(short, long)]
        parents: bool,
    },
    /// 把本地文件（或标准输入）写成一个文件，已存在则覆盖内容
    Put {
        path: String,
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// 读出文件内容到标准输出
    Cat { path: String },
    /// 删除文件或符号链接
    Rm { path: String },
    /// 删除空目录
    Rmdir { path: String },
    /// 改名或移动；目标已存在时覆盖
    Mv {
        src: String,
        dst: String,
        /// 目标已存在则失败
        #[arg(long)]
        no_replace: bool,
        /// 两个名字互换
        #[arg(long)]
        exchange: bool,
    },
    /// 建链接：默认硬链接，-s 建符号链接
    Ln {
        target: String,
        link: String,
        #[arg(short, long)]
        symbolic: bool,
    },
    /// 查看属性
    Stat { path: String },
    /// 改权限位（八进制）
    Chmod { mode: String, path: String },
    /// 改长度
    Truncate { path: String, length: u64 },
    /// 扩展属性
    #[command(subcommand)]
    Xattr(XattrCommand),
}

#[derive(Subcommand)]
pub enum XattrCommand {
    Get {
        path: String,
        name: String,
    },
    Set {
        path: String,
        name: String,
        value: String,
    },
    List {
        path: String,
    },
    Rm {
        path: String,
        name: String,
    },
}

fn e(err: FsError) -> String {
    err.to_string()
}

fn split(path: &str) -> Result<(&str, &str), String> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if name.is_empty() {
        return Err(format!("路径没有名字：{path}"));
    }
    Ok((if dir.is_empty() { "/" } else { dir }, name))
}

/// 解析路径（必须以 / 开头），最后一级不跟随符号链接。
fn resolve(fs: &Fs, ctx: &Ctx, path: &str) -> Result<Ino, String> {
    if !path.starts_with('/') {
        return Err(format!("路径要以 / 开头：{path}"));
    }
    let mut cur = ROOT;
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let mut attr = fs
            .lookup(ctx, cur, part)
            .map_err(|x| format!("{path}：{}", e(x)))?;
        // 中间各级的符号链接：只处理指向绝对路径的，最多跟随 8 次。
        let mut hops = 0;
        while attr.kind == Kind::Symlink && i + 1 < parts.len() {
            hops += 1;
            if hops > 8 {
                return Err(format!("{path}：符号链接层数过多"));
            }
            let target = fs.readlink(attr.ino).map_err(e)?;
            let ino = resolve(fs, ctx, &target)?;
            attr = fs.getattr(ino).map_err(e)?;
        }
        cur = attr.ino;
    }
    Ok(cur)
}

fn parent_of(fs: &Fs, ctx: &Ctx, path: &str) -> Result<(Ino, String), String> {
    let (dir, name) = split(path)?;
    Ok((resolve(fs, ctx, dir)?, name.to_string()))
}

fn kind_char(k: Kind) -> char {
    match k {
        Kind::File => '-',
        Kind::Dir => 'd',
        Kind::Symlink => 'l',
    }
}

fn describe(a: &Attr) -> String {
    format!(
        "{}{:04o} {:>3} {:>5} {:>5} {:>12}  ino={}",
        kind_char(a.kind),
        a.mode,
        a.nlink,
        a.uid,
        a.gid,
        a.length,
        a.ino
    )
}

pub fn run(fs: &Fs, cmd: FileCommand) -> Result<(), String> {
    let ctx = Ctx::root();
    match cmd {
        FileCommand::Ls { path } => {
            let ino = resolve(fs, &ctx, &path)?;
            let attr = fs.getattr(ino).map_err(e)?;
            if attr.kind != Kind::Dir {
                println!("{}  {}", describe(&attr), path);
                return Ok(());
            }
            let mut after: Option<String> = None;
            loop {
                let page = fs.readdir(&ctx, ino, after.as_deref(), 500).map_err(e)?;
                if page.is_empty() {
                    break;
                }
                for ent in &page {
                    let a = fs.getattr(ent.ino).map_err(e)?;
                    let suffix = if ent.kind == Kind::Symlink {
                        format!(" -> {}", fs.readlink(ent.ino).map_err(e)?)
                    } else {
                        String::new()
                    };
                    println!("{}  {}{}", describe(&a), ent.name, suffix);
                }
                after = page.last().map(|x| x.name.clone());
            }
        }
        FileCommand::Mkdir { path, parents } => {
            if parents {
                let mut cur = ROOT;
                for part in path.split('/').filter(|p| !p.is_empty()) {
                    cur = match fs.lookup(&ctx, cur, part) {
                        Ok(a) if a.kind == Kind::Dir => a.ino,
                        Ok(_) => return Err(format!("{part} 不是目录")),
                        Err(FsError::NotFound) => {
                            fs.mkdir(&ctx, cur, part, 0o755, 0o022).map_err(e)?.ino
                        }
                        Err(x) => return Err(e(x)),
                    };
                }
            } else {
                let (dir, name) = parent_of(fs, &ctx, &path)?;
                fs.mkdir(&ctx, dir, &name, 0o755, 0o022).map_err(e)?;
            }
        }
        FileCommand::Put { path, file } => {
            let mut data = Vec::new();
            match file {
                Some(p) => data = std::fs::read(&p).map_err(|x| format!("{}：{x}", p.display()))?,
                None => {
                    std::io::stdin()
                        .read_to_end(&mut data)
                        .map_err(|x| x.to_string())?;
                }
            }
            let (dir, name) = parent_of(fs, &ctx, &path)?;
            let ino = match fs.lookup(&ctx, dir, &name) {
                Ok(a) => a.ino,
                Err(FsError::NotFound) => fs.create(&ctx, dir, &name, 0o644, 0o022).map_err(e)?.ino,
                Err(x) => return Err(e(x)),
            };
            fs.open(&ctx, ino, false, true).map_err(e)?;
            let r = (|| {
                fs.setattr(
                    &ctx,
                    ino,
                    &SetAttr {
                        size: Some(0),
                        ..Default::default()
                    },
                )?;
                fs.write(&ctx, ino, 0, &data)?;
                fs.flush(ino)
            })();
            fs.close(ino).map_err(e)?;
            r.map_err(e)?;
            println!("已写入 {} 字节", data.len());
        }
        FileCommand::Cat { path } => {
            let ino = resolve(fs, &ctx, &path)?;
            fs.open(&ctx, ino, true, false).map_err(e)?;
            let r = (|| {
                let len = fs.getattr(ino)?.length;
                let mut out = std::io::stdout().lock();
                let mut off = 0;
                while off < len {
                    let chunk = fs.read(ino, off, (4 << 20).min(len - off))?;
                    if chunk.is_empty() {
                        break;
                    }
                    off += chunk.len() as u64;
                    out.write_all(&chunk)
                        .map_err(|x| FsError::Meta(x.to_string()))?;
                }
                Ok(())
            })();
            fs.close(ino).map_err(e)?;
            r.map_err(e)?;
        }
        FileCommand::Rm { path } => {
            let (dir, name) = parent_of(fs, &ctx, &path)?;
            fs.unlink(&ctx, dir, &name).map_err(e)?;
        }
        FileCommand::Rmdir { path } => {
            let (dir, name) = parent_of(fs, &ctx, &path)?;
            fs.rmdir(&ctx, dir, &name).map_err(e)?;
        }
        FileCommand::Mv {
            src,
            dst,
            no_replace,
            exchange,
        } => {
            let (sd, sn) = parent_of(fs, &ctx, &src)?;
            // 目标是已存在的目录时，移到它里面（同 mv 的惯例）。
            let (dd, dn) = match resolve(fs, &ctx, &dst) {
                Ok(i) if !exchange && fs.getattr(i).map_err(e)?.kind == Kind::Dir => {
                    (i, sn.clone())
                }
                _ => parent_of(fs, &ctx, &dst)?,
            };
            fs.rename(
                &ctx,
                sd,
                &sn,
                dd,
                &dn,
                RenameFlags {
                    no_replace,
                    exchange,
                },
            )
            .map_err(e)?;
        }
        FileCommand::Ln {
            target,
            link,
            symbolic,
        } => {
            let (dir, name) = parent_of(fs, &ctx, &link)?;
            if symbolic {
                fs.symlink(&ctx, dir, &name, &target).map_err(e)?;
            } else {
                let ino = resolve(fs, &ctx, &target)?;
                fs.link(&ctx, ino, dir, &name).map_err(e)?;
            }
        }
        FileCommand::Stat { path } => {
            let ino = resolve(fs, &ctx, &path)?;
            let a = fs.getattr(ino).map_err(e)?;
            println!("{}", describe(&a));
            println!(
                "修改 {}  变更 {}  访问 {}（毫秒）",
                a.mtime.0, a.ctime.0, a.atime.0
            );
        }
        FileCommand::Chmod { mode, path } => {
            let m = u16::from_str_radix(&mode, 8).map_err(|_| format!("不是八进制权限：{mode}"))?;
            let ino = resolve(fs, &ctx, &path)?;
            fs.setattr(
                &ctx,
                ino,
                &SetAttr {
                    mode: Some(m),
                    ..Default::default()
                },
            )
            .map_err(e)?;
        }
        FileCommand::Truncate { path, length } => {
            let ino = resolve(fs, &ctx, &path)?;
            fs.setattr(
                &ctx,
                ino,
                &SetAttr {
                    size: Some(length),
                    ..Default::default()
                },
            )
            .map_err(e)?;
        }
        FileCommand::Xattr(x) => match x {
            XattrCommand::Get { path, name } => {
                let ino = resolve(fs, &ctx, &path)?;
                let v = fs.get_xattr(&ctx, ino, &name).map_err(e)?;
                std::io::stdout().write_all(&v).map_err(|x| x.to_string())?;
                println!();
            }
            XattrCommand::Set { path, name, value } => {
                let ino = resolve(fs, &ctx, &path)?;
                fs.set_xattr(&ctx, ino, &name, value.as_bytes(), XattrFlag::Any)
                    .map_err(e)?;
            }
            XattrCommand::List { path } => {
                let ino = resolve(fs, &ctx, &path)?;
                for n in fs.list_xattr(ino).map_err(e)? {
                    println!("{n}");
                }
            }
            XattrCommand::Rm { path, name } => {
                let ino = resolve(fs, &ctx, &path)?;
                fs.remove_xattr(&ctx, ino, &name).map_err(e)?;
            }
        },
    }
    Ok(())
}
