//! 命令行这一侧：发现有常驻进程在运行，就把命令转给它。

use std::io::{Read, Write};
use std::path::PathBuf;

use crate::cli::*;
use crate::daemon::daemon_lock_path;
use crate::{files, mounts, remote};

/// 常驻进程在运行时，返回它的连接信息。靠 `.daemon` 锁判断有没有，连接信息只是线索。
pub(crate) fn running_daemon(db: &std::path::Path) -> Result<Option<remote::Endpoint>, Failure> {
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
pub(crate) fn forward(command: &Command, ep: &remote::Endpoint) -> Result<(), Failure> {
    // 挂载点要换成绝对路径：常驻进程的当前目录和这里不一样。
    let abs = |p: &PathBuf| mounts::normalize(p).map(|x| x.display().to_string());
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
