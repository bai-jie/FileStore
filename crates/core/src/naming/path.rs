//! 按路径字符串查找：命令行和网页界面共用。

use super::{Ctx, Fs, Ino, Kind, ROOT};

pub fn split(path: &str) -> Result<(&str, &str), String> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if name.is_empty() {
        return Err(format!("路径没有名字：{path}"));
    }
    Ok((if dir.is_empty() { "/" } else { dir }, name))
}

/// 解析路径（必须以 / 开头），最后一级不跟随符号链接。
pub fn resolve(fs: &Fs, ctx: &Ctx, path: &str) -> Result<Ino, String> {
    if !path.starts_with('/') {
        return Err(format!("路径要以 / 开头：{path}"));
    }
    let mut cur = ROOT;
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    for (i, part) in parts.iter().enumerate() {
        let mut attr = fs
            .lookup(ctx, cur, part)
            .map_err(|x| format!("{path}：{x}"))?;
        // 中间各级的符号链接：只处理指向绝对路径的，最多跟随 8 次。
        let mut hops = 0;
        while attr.kind == Kind::Symlink && i + 1 < parts.len() {
            hops += 1;
            if hops > 8 {
                return Err(format!("{path}：符号链接层数过多"));
            }
            let target = fs.readlink(attr.ino).map_err(|x| x.to_string())?;
            let ino = resolve(fs, ctx, &target)?;
            attr = fs.getattr(ino).map_err(|x| x.to_string())?;
        }
        cur = attr.ino;
    }
    Ok(cur)
}

pub fn parent_of(fs: &Fs, ctx: &Ctx, path: &str) -> Result<(Ino, String), String> {
    let (dir, name) = split(path)?;
    Ok((resolve(fs, ctx, dir)?, name.to_string()))
}
