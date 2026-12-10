//! WebDAV：把文件系统挂在 `/dav/` 下，系统自带的网络驱动器、文件管理器和 `rclone` 都能连。
//!
//! 实现的是常用的那部分：`OPTIONS`、`PROPFIND`、`PROPPATCH`（只回应不保存）、`GET`/`HEAD`（含单段
//! `Range`）、`PUT`（先写临时名再改名，中断不会留下半个文件）、`DELETE`（目录递归）、`MKCOL`、
//! `MOVE`、`COPY`，以及只有形式的 `LOCK`/`UNLOCK`（有些客户端不拿到锁就不肯写）。
//! 设置环境变量 `FILESTORE_DAV_AUTH=用户名:密码` 后要求 HTTP Basic 认证。

use std::io::{Read, Write};

use filestore_core::naming::{Attr, Ctx, Fs, FsError, Ino, Kind, ROOT, RenameFlags};

use crate::Services;
use crate::http::{Request, Response};

const PREFIX: &str = "/dav";
const ALLOW: &str =
    "OPTIONS, PROPFIND, PROPPATCH, GET, HEAD, PUT, DELETE, MKCOL, MOVE, COPY, LOCK, UNLOCK";

type R = Result<Response, FsError>;

fn status(code: u16) -> Response {
    let mut r = Response::json(code, String::new());
    r.content_type = "text/plain".into();
    r
}

fn xml(code: u16, body: String) -> Response {
    let mut r = Response::json(code, body);
    r.content_type = "application/xml; charset=utf-8".into();
    r
}

fn code_of(e: &FsError) -> u16 {
    match e {
        FsError::NotFound => 404,
        FsError::Exists => 405,
        FsError::NotDir => 409,
        FsError::IsDir => 405,
        FsError::NotEmpty => 409,
        FsError::Access | FsError::Perm => 403,
        FsError::Invalid => 400,
        FsError::NameTooLong => 414,
        FsError::Data(_) => 507,
        _ => 500,
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 路径里的每一段做百分号编码（保留 `/`）。
fn href(path: &str, dir: bool) -> String {
    let mut out = String::from(PREFIX);
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        out.push('/');
        for b in seg.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    if out == PREFIX || dir {
        out.push('/');
    }
    out
}

/// `/dav/a/b` 去掉前缀，得到 `/a/b`；去掉末尾的斜杠。
fn fs_path(url_path: &str) -> String {
    let p = url_path.strip_prefix(PREFIX).unwrap_or(url_path);
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        "/".into()
    } else {
        p.to_string()
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn lookup(fs: &Fs, ctx: &Ctx, path: &str) -> Result<Attr, FsError> {
    let mut cur = fs.getattr(ROOT)?;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        cur = fs.lookup(ctx, cur.ino, part)?;
    }
    Ok(cur)
}

/// 父目录和最后一级的名字；路径是根时没有名字。
fn parent(fs: &Fs, ctx: &Ctx, path: &str) -> Result<(Ino, String), FsError> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = trimmed.rsplit_once('/').ok_or(FsError::Invalid)?;
    if name.is_empty() {
        return Err(FsError::Invalid);
    }
    let p = lookup(fs, ctx, dir)?;
    if p.kind != Kind::Dir {
        return Err(FsError::NotDir);
    }
    Ok((p.ino, name.to_string()))
}

/// 写入类操作的父目录：上级不存在按协议是 409，不是 404。
fn parent_w(fs: &Fs, ctx: &Ctx, path: &str) -> Result<(Ino, String), FsError> {
    parent(fs, ctx, path).map_err(|e| {
        if e == FsError::NotFound {
            FsError::NotDir
        } else {
            e
        }
    })
}

// ---- 时间 ----

fn civil(ms: u64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi, s) = (
        (rem / 3600) as u32,
        ((rem % 3600) / 60) as u32,
        (rem % 60) as u32,
    );
    // 公历日期（Howard Hinnant 的算法）。
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let wd = ((days + 4).rem_euclid(7)) as u32; // 1970-01-01 是星期四
    (if m <= 2 { y + 1 } else { y }, m, d, h, mi, s, wd)
}

fn http_date(ms: u64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (y, m, d, h, mi, s, wd) = civil(ms);
    format!(
        "{}, {d:02} {} {y} {h:02}:{mi:02}:{s:02} GMT",
        DAYS[wd as usize],
        MONTHS[(m - 1) as usize]
    )
}

fn iso_date(ms: u64) -> String {
    let (y, m, d, h, mi, s, _) = civil(ms);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

// ---- 认证和入口 ----

fn authorized(req: &Request) -> bool {
    let Ok(want) = std::env::var("FILESTORE_DAV_AUTH") else {
        return true;
    };
    let Some(v) = req.headers.get("authorization") else {
        return false;
    };
    let Some(b64) = v.strip_prefix("Basic ") else {
        return false;
    };
    base64_decode(b64.trim()).is_some_and(|got| got == want.as_bytes())
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub fn handle(svc: &Services, mut req: Request) -> Response {
    if !authorized(&req) {
        let mut r = status(401);
        r.extra.push((
            "WWW-Authenticate".into(),
            "Basic realm=\"FileStore\"".into(),
        ));
        return r;
    }
    let ctx = Ctx::root();
    let path = fs_path(&req.path);
    let fs = &svc.fs;
    let result = match req.method.as_str() {
        "OPTIONS" => {
            let mut r = status(200);
            r.extra.push(("DAV".into(), "1, 2".into()));
            r.extra.push(("Allow".into(), ALLOW.into()));
            r.extra.push(("MS-Author-Via".into(), "DAV".into()));
            Ok(r)
        }
        "PROPFIND" => propfind(fs, &ctx, &req, &path),
        "PROPPATCH" => Ok(xml(
            207,
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>{}</D:href><D:propstat><D:prop/><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>",
                esc(&href(&path, false))
            ),
        )),
        "GET" | "HEAD" => get(fs, &ctx, &req, &path),
        "PUT" => put(fs, &ctx, &mut req, &path),
        "DELETE" => delete(fs, &ctx, &path),
        "MKCOL" => mkcol(fs, &ctx, &path),
        "MOVE" | "COPY" => move_copy(fs, &ctx, &req, &path),
        "LOCK" => Ok(lock(&path)),
        "UNLOCK" => Ok(status(204)),
        _ => {
            let mut r = status(405);
            r.extra.push(("Allow".into(), ALLOW.into()));
            Ok(r)
        }
    };
    result.unwrap_or_else(|e| status(code_of(&e)))
}

// ---- 方法 ----

fn prop_entry(path: &str, a: &Attr) -> String {
    let dir = a.kind == Kind::Dir;
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let mut props = format!(
        "<D:displayname>{}</D:displayname><D:creationdate>{}</D:creationdate><D:getlastmodified>{}</D:getlastmodified>",
        esc(name),
        iso_date(a.ctime.0),
        http_date(a.mtime.0)
    );
    if dir {
        props.push_str("<D:resourcetype><D:collection/></D:resourcetype>");
    } else {
        props.push_str(&format!(
            "<D:resourcetype/><D:getcontentlength>{}</D:getcontentlength><D:getcontenttype>application/octet-stream</D:getcontenttype>",
            a.length
        ));
    }
    format!(
        "<D:response><D:href>{}</D:href><D:propstat><D:prop>{props}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
        esc(&href(path, dir))
    )
}

fn propfind(fs: &Fs, ctx: &Ctx, req: &Request, path: &str) -> R {
    let a = lookup(fs, ctx, path)?;
    let depth = req
        .headers
        .get("depth")
        .map(String::as_str)
        .unwrap_or("infinity");
    let mut body =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
    body.push_str(&prop_entry(path, &a));
    if a.kind == Kind::Dir && depth != "0" {
        // “infinity”按一层处理：整棵树可能很大，客户端会自己逐层展开。
        let mut after: Option<String> = None;
        loop {
            let page = fs.readdir(ctx, a.ino, after.as_deref(), 500)?;
            if page.is_empty() {
                break;
            }
            for e in &page {
                if e.name == "." || e.name == ".." {
                    continue;
                }
                if let Ok(ca) = fs.getattr(e.ino) {
                    let child = format!("{}/{}", path.trim_end_matches('/'), e.name);
                    body.push_str(&prop_entry(&child, &ca));
                }
            }
            after = page.last().map(|e| e.name.clone());
        }
    }
    body.push_str("</D:multistatus>");
    Ok(xml(207, body))
}

fn get(fs: &std::sync::Arc<Fs>, ctx: &Ctx, req: &Request, path: &str) -> R {
    let a = lookup(fs, ctx, path)?;
    if a.kind == Kind::Dir {
        return Ok(status(405));
    }
    if a.kind != Kind::File {
        return Err(FsError::Invalid);
    }
    let (mut start, mut end) = (0u64, a.length);
    let mut partial = false;
    if let Some(r) = req
        .headers
        .get("range")
        .and_then(|r| r.strip_prefix("bytes="))
    {
        // 只处理单段：`a-b`、`a-`、`-n`。
        let (s, e) = r.split_once('-').unwrap_or(("", ""));
        let parsed = match (s.parse::<u64>(), e.parse::<u64>()) {
            (Ok(s), Ok(e)) => Some((s, (e + 1).min(a.length))),
            (Ok(s), Err(_)) if e.is_empty() => Some((s, a.length)),
            (Err(_), Ok(n)) if s.is_empty() => Some((a.length.saturating_sub(n), a.length)),
            _ => None,
        };
        match parsed {
            Some((s, e)) if s < e => {
                (start, end) = (s, e);
                partial = true;
            }
            Some(_) => {
                let mut r = status(416);
                r.extra
                    .push(("Content-Range".into(), format!("bytes */{}", a.length)));
                return Ok(r);
            }
            None => {}
        }
    }
    let mut r = status(if partial { 206 } else { 200 });
    r.content_type = "application/octet-stream".into();
    r.extra.push(("Accept-Ranges".into(), "bytes".into()));
    r.extra.push(("Last-Modified".into(), http_date(a.mtime.0)));
    if partial {
        r.extra.push((
            "Content-Range".into(),
            format!("bytes {}-{}/{}", start, end - 1, a.length),
        ));
    }
    if req.method == "HEAD" {
        // 头里的长度要是实际内容的长度，响应体为空。
        r.extra
            .push(("X-Content-Length".into(), (end - start).to_string()));
        return Ok(r);
    }
    fs.open(ctx, a.ino, true, false)?;
    let (fs, ino, ctx) = (fs.clone(), a.ino, ctx.clone());
    let _ = &ctx;
    r.stream = Some((
        end - start,
        Box::new(move |w: &mut dyn Write| {
            let result = (|| {
                let mut off = start;
                while off < end {
                    let chunk = fs
                        .read(ino, off, (end - off).min(1 << 20))
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    if chunk.is_empty() {
                        break;
                    }
                    w.write_all(&chunk)?;
                    off += chunk.len() as u64;
                }
                Ok(())
            })();
            let _ = fs.close(ino);
            result
        }),
    ));
    Ok(r)
}

fn put(fs: &Fs, ctx: &Ctx, req: &mut Request, path: &str) -> R {
    let (dir, name) = parent_w(fs, ctx, path)?;
    let created = match fs.lookup(ctx, dir, &name) {
        Ok(a) if a.kind == Kind::Dir => return Ok(status(405)),
        Ok(_) => false,
        Err(FsError::NotFound) => true,
        Err(e) => return Err(e),
    };
    if req.headers.get("if-none-match").map(String::as_str) == Some("*") && !created {
        return Ok(status(412));
    }
    // 先写成临时名再改名覆盖：写到一半断开不会留下半个文件，也不会毁掉原来的文件。
    let tmp = format!(".dav-upload-{:016x}", rand_u64());
    let a = fs.create(ctx, dir, &tmp, 0o644, 0o022)?;
    fs.open(ctx, a.ino, false, true)?;
    let result = (|| -> Result<(), String> {
        let mut off = 0u64;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = req.body.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            fs.write(ctx, a.ino, off, &buf[..n])
                .map_err(|e| e.to_string())?;
            off += n as u64;
        }
        if off != req.body_len {
            return Err("请求体不完整".into());
        }
        fs.flush(a.ino).map_err(|e| e.to_string())
    })();
    let _ = fs.close(a.ino);
    if let Err(msg) = result {
        let _ = fs.unlink(ctx, dir, &tmp);
        return Ok(Response::error(400, &msg));
    }
    if let Err(e) = fs.rename(ctx, dir, &tmp, dir, &name, RenameFlags::default()) {
        let _ = fs.unlink(ctx, dir, &tmp);
        return Err(e);
    }
    Ok(status(if created { 201 } else { 204 }))
}

fn rand_u64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    );
    h.finish()
}

fn delete(fs: &Fs, ctx: &Ctx, path: &str) -> R {
    let (dir, name) = parent(fs, ctx, path)?;
    let a = fs.lookup(ctx, dir, &name)?;
    remove_any(fs, ctx, dir, &name, &a)?;
    Ok(status(204))
}

fn remove_any(fs: &Fs, ctx: &Ctx, dir: Ino, name: &str, a: &Attr) -> Result<(), FsError> {
    if a.kind != Kind::Dir {
        return fs.unlink(ctx, dir, name);
    }
    loop {
        let page = fs.readdir(ctx, a.ino, None, 500)?;
        let mut any = false;
        for e in page.iter().filter(|e| e.name != "." && e.name != "..") {
            any = true;
            let ca = fs.getattr(e.ino)?;
            remove_any(fs, ctx, a.ino, &e.name, &ca)?;
        }
        if !any {
            break;
        }
    }
    fs.rmdir(ctx, dir, name)
}

fn mkcol(fs: &Fs, ctx: &Ctx, path: &str) -> R {
    let (dir, name) = parent_w(fs, ctx, path)?;
    match fs.mkdir(ctx, dir, &name, 0o755, 0o022) {
        Ok(_) => Ok(status(201)),
        Err(FsError::Exists) => Ok(status(405)),
        Err(e) => Err(e),
    }
}

fn destination(req: &Request) -> Option<String> {
    let d = req.headers.get("destination")?;
    let path = match d.find("://") {
        Some(i) => &d[i + 3..][d[i + 3..].find('/')?..],
        None => d.as_str(),
    };
    let path = percent_decode(path.split('?').next().unwrap_or(path));
    if path != PREFIX && !path.starts_with("/dav/") {
        return None;
    }
    Some(fs_path(&path))
}

fn move_copy(fs: &Fs, ctx: &Ctx, req: &Request, src: &str) -> R {
    let Some(dst) = destination(req) else {
        return Ok(status(502));
    };
    let overwrite = req
        .headers
        .get("overwrite")
        .map(|v| v != "F")
        .unwrap_or(true);
    let (sd, sn) = parent(fs, ctx, src)?;
    let sa = fs.lookup(ctx, sd, &sn)?;
    if src.trim_end_matches('/') == dst.trim_end_matches('/') {
        return Ok(status(403));
    }
    if sa.kind == Kind::Dir
        && format!("{}/", dst.trim_end_matches('/'))
            .starts_with(&format!("{}/", src.trim_end_matches('/')))
    {
        return Ok(status(403));
    }
    let (dd, dn) = parent_w(fs, ctx, &dst)?;
    let existing = fs.lookup(ctx, dd, &dn);
    let replaced = existing.is_ok();
    if let Ok(da) = &existing {
        if !overwrite {
            return Ok(status(412));
        }
        // 目标已有：先删掉（目录连同内容），再放过来。
        remove_any(fs, ctx, dd, &dn, da)?;
    }
    if req.method == "MOVE" {
        fs.rename(ctx, sd, &sn, dd, &dn, RenameFlags::default())?;
    } else {
        copy_tree(fs, ctx, &sa, dd, &dn)?;
    }
    Ok(status(if replaced { 204 } else { 201 }))
}

fn copy_tree(fs: &Fs, ctx: &Ctx, src: &Attr, dir: Ino, name: &str) -> Result<(), FsError> {
    match src.kind {
        Kind::Dir => {
            let d = fs.mkdir(ctx, dir, name, src.mode & 0o7777, 0)?;
            let mut after: Option<String> = None;
            loop {
                let page = fs.readdir(ctx, src.ino, after.as_deref(), 500)?;
                if page.is_empty() {
                    break;
                }
                for e in page.iter().filter(|e| e.name != "." && e.name != "..") {
                    let ca = fs.getattr(e.ino)?;
                    copy_tree(fs, ctx, &ca, d.ino, &e.name)?;
                }
                after = page.last().map(|e| e.name.clone());
            }
            Ok(())
        }
        Kind::File => {
            let f = fs.create(ctx, dir, name, src.mode & 0o7777, 0)?;
            fs.open(ctx, f.ino, false, true)?;
            fs.open(ctx, src.ino, true, false)?;
            let r = (|| {
                let mut off = 0u64;
                while off < src.length {
                    let chunk = fs.read(src.ino, off, (src.length - off).min(1 << 20))?;
                    if chunk.is_empty() {
                        break;
                    }
                    fs.write(ctx, f.ino, off, &chunk)?;
                    off += chunk.len() as u64;
                }
                fs.flush(f.ino)
            })();
            let _ = fs.close(src.ino);
            let _ = fs.close(f.ino);
            r
        }
        Kind::Symlink => {
            let t = fs.readlink(src.ino)?;
            fs.symlink(ctx, dir, name, &t).map(|_| ())
        }
        _ => Err(FsError::Invalid),
    }
}

fn lock(path: &str) -> Response {
    // 只是形式上的锁：单用户场景下，客户端要求拿到锁才肯写，这里总是给。
    let token = format!("opaquelocktoken:{:016x}", rand_u64());
    xml(
        200,
        format!(
            r#"<?xml version="1.0" encoding="utf-8"?><D:prop xmlns:D="DAV:"><D:lockdiscovery><D:activelock><D:locktype><D:write/></D:locktype><D:lockscope><D:exclusive/></D:lockscope><D:depth>infinity</D:depth><D:timeout>Second-3600</D:timeout><D:locktoken><D:href>{token}</D:href></D:locktoken><D:lockroot><D:href>{}</D:href></D:lockroot></D:activelock></D:lockdiscovery></D:prop>"#,
            esc(&href(path, false))
        ),
    )
}
