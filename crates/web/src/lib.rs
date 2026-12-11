//! 网页界面的服务端：本地 HTTP + JSON 接口，页面内嵌在二进制里。
//!
//! 写操作（非 GET）要带 `X-Requested-With: filestore` 头。没有设置登录时，`Host`、`Origin`
//! 必须是本机地址，防止别的网页借浏览器发请求；会在服务器上做事的操作（挂载、浏览目录）
//! 只接受来自本机的连接。设置环境变量 `FILESTORE_AUTH=用户名:密码` 后，所有请求（界面、接口、
//! WebDAV）都要通过 HTTP Basic 认证，认证通过的请求可以从别处访问和管理。

mod dav;
mod http;
mod json;
mod mounts_api;

pub use mounts_api::{MountControl, MountInfo};

use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use filestore_core::data::DataLayer;
use filestore_core::locations::{self, LiveLocations};
use filestore_core::meta::Meta;
use filestore_core::naming::path::{parent_of, resolve};
use filestore_core::naming::{Attr, Ctx, Fs, Ino, Kind, ROOT, SetAttr};
use filestore_core::placement::{Locations, Observed, Tags};
use filestore_core::policy_store;
use filestore_core::storage::{Config, builtin_drivers};

use http::{Request, Response};

const INDEX: &str = include_str!("../assets/index.html");

/// 界面用到的各部分。
pub struct Services {
    pub fs: Arc<Fs>,
    pub meta: Arc<Meta>,
    pub layer: Arc<DataLayer>,
    pub live: Arc<LiveLocations>,
    /// 启动时没接入的存储位置：（名字，原因）。
    pub problems: Vec<(String, String)>,
    /// 界面里最近的后台事件（新的在后）。
    pub events: Arc<Mutex<Vec<String>>>,
    /// 元数据库文件的路径，界面里提醒用户备份。
    pub db_path: String,
    /// 管理挂载的能力；没有就没有挂载功能。
    pub mounts: Option<Arc<dyn MountControl>>,
}

pub struct Server {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn serve(svc: Arc<Services>, addr: &str) -> std::io::Result<Server> {
    spawn(addr, Arc::new(move |req| handle(&svc, req)))
}

/// 创建文件系统的回调：参数是 tile 大小（字节）和用户在页面上改过的元数据库路径。
pub type CreateFn = Arc<dyn Fn(u64, Option<String>) -> Result<(), String> + Send + Sync>;

/// 监听地址是不是本机：只有本机的页面才允许改元数据库的路径。
fn listen_is_loopback(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map_or(addr, |(h, _)| h);
    let host = host.trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 还没有文件系统时的服务：只有一个创建页面。`create` 成功后由调用方停掉它，
/// 换成正常的服务；页面会一直等到正常的服务起来再刷新。
/// `db_path` 是默认的元数据库路径，页面上显示它。
pub fn serve_setup(addr: &str, db_path: String, create: CreateFn) -> std::io::Result<Server> {
    let can_choose = listen_is_loopback(addr);
    spawn(
        addr,
        Arc::new(move |req| handle_setup(&create, &db_path, can_choose, req)),
    )
}

pub const DEFAULT_TILE_SIZE: u64 = 64 * 1024 * 1024;

fn handle_setup(create: &CreateFn, db_path: &str, can_choose: bool, req: Request) -> Response {
    if let Some(r) = guard(&req) {
        return r;
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => index_page(),
        ("GET", "/api/setup") => Response::json(
            200,
            json::object(&[
                ("needed", "true".into()),
                ("default_tile_size", DEFAULT_TILE_SIZE.to_string()),
                ("db_path", json::string(db_path)),
                ("can_choose_path", can_choose.to_string()),
            ]),
        ),
        ("POST", "/api/setup/create") => {
            if req.headers.get("x-requested-with").map(String::as_str) != Some("filestore") {
                return Response::error(403, "missing X-Requested-With");
            }
            let tile = match param(&req, "tile_size").map(|s| s.parse::<u64>()) {
                Ok(Ok(n)) if n > 0 => n,
                Ok(_) => return Response::error(400, "tile 大小必须是正整数"),
                Err((c, m)) => return Response::error(c, &m),
            };
            let path = param(&req, "path").ok().filter(|p| !p.is_empty());
            if path.is_some() && !can_choose {
                return Response::error(403, "服务没有监听在本机地址，不能在页面上改路径");
            }
            match create(tile, path.map(str::to_string)) {
                Ok(()) => ok(),
                Err(e) => Response::error(500, &e),
            }
        }
        _ => Response::error(503, "还没有创建文件系统"),
    }
}

fn spawn(
    addr: &str,
    handler: Arc<dyn Fn(Request) -> Response + Send + Sync>,
) -> std::io::Result<Server> {
    let listener = TcpListener::bind(addr)?;
    let addr = listener.local_addr()?;
    if !addr.ip().is_loopback() && !auth_configured() {
        eprintln!(
            "警告：界面监听在 {addr}，没有登录保护，同网络的人都能管理你的文件；可设置环境变量 FILESTORE_AUTH=用户名:密码"
        );
    }
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let handle = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    let handler = handler.clone();
                    std::thread::spawn(move || {
                        let resp = match http::read_request(&stream) {
                            Ok(req) => handler(req),
                            Err(code) => Response::error(code, "bad request"),
                        };
                        http::write_response(&stream, resp);
                        // 请求体没读完就关连接，系统会发 RST，客户端可能读不到响应：
                        // 先关写端，再把对方还在发的内容有限地读掉。
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = std::io::copy(&mut (&stream).take(1 << 20), &mut std::io::sink());
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    Ok(Server {
        addr,
        stop,
        handle: Some(handle),
    })
}

fn is_local_host(h: &str) -> bool {
    let host = h.rsplit_once(':').map_or(h, |(a, p)| {
        if p.chars().all(|c| c.is_ascii_digit()) {
            a
        } else {
            h
        }
    });
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Host 和 Origin 检查，拒绝时返回响应。
/// 是否设置了登录（环境变量 `FILESTORE_AUTH=用户名:密码`）。
pub(crate) fn auth_configured() -> bool {
    std::env::var("FILESTORE_AUTH").is_ok_and(|v| !v.is_empty())
}

fn authorized(req: &Request) -> bool {
    let Ok(want) = std::env::var("FILESTORE_AUTH") else {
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

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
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

fn guard(req: &Request) -> Option<Response> {
    if auth_configured() {
        // 有登录保护时，没有通过认证的请求一律拒绝；通过的可以从任何地址访问，
        // Host 和 Origin 的限制不再需要。
        if authorized(req) {
            return None;
        }
        let mut r = Response::error(401, "需要登录");
        r.extra.push((
            "WWW-Authenticate".into(),
            "Basic realm=\"FileStore\"".into(),
        ));
        return Some(r);
    }
    if svc_is_loopback_required() {
        match req.headers.get("host") {
            Some(h) if is_local_host(h) => {}
            _ => return Some(Response::error(403, "host not allowed")),
        }
        if let Some(o) = req.headers.get("origin") {
            let host = o.split("://").nth(1).unwrap_or("");
            if !is_local_host(host) {
                return Some(Response::error(403, "origin not allowed"));
            }
        }
    }
    None
}

fn index_page() -> Response {
    Response {
        status: 200,
        content_type: "text/html; charset=utf-8".into(),
        extra: vec![],
        body: INDEX.as_bytes().to_vec(),
        stream: None,
    }
}

fn handle(svc: &Services, mut req: Request) -> Response {
    if let Some(r) = guard(&req) {
        return r;
    }
    if req.path == "/dav" || req.path.starts_with("/dav/") {
        return dav::handle(svc, req);
    }
    if req.method != "GET"
        && req.headers.get("x-requested-with").map(String::as_str) != Some("filestore")
    {
        return Response::error(403, "missing X-Requested-With");
    }
    if req.method != "GET" && req.method != "POST" {
        return Response::error(405, "method not allowed");
    }
    if req.path == "/" {
        return index_page();
    }
    let result = route(svc, &mut req);
    match result {
        Ok(r) => r,
        Err((code, msg)) => Response::error(code, &msg),
    }
}

/// Host 校验始终开启（监听在非本机地址时用户也是用自己的地址访问，这时放开）。
fn svc_is_loopback_required() -> bool {
    std::env::var("FILESTORE_WEB_ANY_HOST").is_err()
}

type R = Result<Response, (u16, String)>;

fn bad(msg: impl ToString) -> (u16, String) {
    (400, msg.to_string())
}

fn fs_err(e: impl ToString) -> (u16, String) {
    let m = e.to_string();
    let code = if m.contains("不存在") {
        404
    } else if m.contains("已存在") || m.contains("非空") {
        409
    } else {
        400
    };
    (code, m)
}

fn param<'a>(req: &'a Request, name: &str) -> Result<&'a str, (u16, String)> {
    req.query
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| bad(format!("缺少参数 {name}")))
}

fn need_post(req: &Request) -> Result<(), (u16, String)> {
    if req.method == "POST" {
        Ok(())
    } else {
        Err((405, "需要 POST".into()))
    }
}

fn route(svc: &Services, req: &mut Request) -> R {
    let ctx = Ctx::root();
    match req.path.as_str() {
        "/api/status" => Ok(status(svc)),
        "/api/locations" => Ok(Response::json(200, locations_json(svc))),
        "/api/events" => {
            let ev = svc.events.lock().unwrap();
            Ok(Response::json(
                200,
                json::array(ev.iter().map(|e| json::string(e)).collect()),
            ))
        }
        "/api/location/intent" => {
            need_post(req)?;
            let intent = locations::parse_intent(param(req, "intent")?)
                .ok_or_else(|| bad("意图只能是 enabled、read-only、offline、draining"))?;
            locations::set_intent(&svc.meta, param(req, "name")?, intent).map_err(fs_err)?;
            svc.live.invalidate();
            Ok(ok())
        }
        "/api/setup" => Ok(Response::json(
            200,
            json::object(&[("needed", "false".into())]),
        )),
        "/api/mounts" => mounts_api::mounts(svc, req),
        "/api/mounts/mount" => mounts_api::mount(svc, req),
        "/api/mounts/umount" => mounts_api::umount(svc, req),
        "/api/browse" => mounts_api::browse(req),
        "/api/browse/mkdir" => mounts_api::make_dir(req),
        "/api/location/usage" => {
            let o = locations::occupancy(&svc.meta, param(req, "name")?).map_err(fs_err)?;
            Ok(Response::json(
                200,
                json::object(&[
                    ("replicas", o.replicas.to_string()),
                    ("only_copy", o.only_copy.to_string()),
                    ("only_copy_bytes", o.only_copy_bytes.to_string()),
                    ("pending_deletes", o.pending_deletes.to_string()),
                ]),
            ))
        }
        "/api/location/remove" => {
            need_post(req)?;
            let name = param(req, "name")?;
            let id = locations::list(&svc.meta)
                .map_err(fs_err)?
                .into_iter()
                .find(|r| r.name == name)
                .map(|r| r.id);
            let lost = locations::remove(&svc.meta, name, param(req, "force").is_ok())
                .map_err(|e| (409, e.to_string()))?;
            if let Some(id) = id {
                svc.live.detach(&svc.layer, id);
            }
            Ok(Response::json(
                200,
                json::object(&[("lost", lost.to_string())]),
            ))
        }
        "/api/location/tags" => {
            need_post(req)?;
            let mut tags = Tags::new();
            for kv in param(req, "tags")?.split(',').filter(|s| !s.is_empty()) {
                let (k, v) = kv
                    .split_once('=')
                    .ok_or_else(|| bad("标签写成 键=值，用逗号分隔"))?;
                tags.insert(k.to_string(), v.to_string());
            }
            locations::set_tags(&svc.meta, param(req, "name")?, &tags).map_err(fs_err)?;
            svc.live.invalidate();
            Ok(ok())
        }
        "/api/drivers" => Ok(Response::json(
            200,
            json::array(
                builtin_drivers()
                    .iter()
                    .map(|d| {
                        let i = d.info();
                        json::object(&[
                            ("name", json::string(&i.name)),
                            ("description", json::string(&i.description)),
                        ])
                    })
                    .collect(),
            ),
        )),
        "/api/location/add" => {
            need_post(req)?;
            let mut cfg = Config::new();
            for line in param(req, "config")?
                .lines()
                .filter(|l| !l.trim().is_empty())
            {
                let (k, v) = line
                    .split_once('=')
                    .ok_or_else(|| bad("配置项要写成 键=值，一行一个"))?;
                cfg = cfg.with(k.trim(), v.trim());
            }
            let name = param(req, "name")?;
            let drivers = builtin_drivers();
            locations::add(
                &svc.meta,
                &drivers,
                &filestore_core::clock::SystemClock,
                name,
                param(req, "driver")?,
                cfg,
            )
            .map_err(fs_err)?;
            // 添加成功后立即接入，不用重启。
            svc.live
                .attach_new(&svc.layer, &drivers, name)
                .map_err(|e| (500, e))?;
            Ok(ok())
        }
        "/api/policy" => {
            if req.method == "POST" {
                if let Ok(c) = param(req, "copies") {
                    let copies: usize = c.parse().map_err(|_| bad("份数要是正整数"))?;
                    let spread = req
                        .query
                        .get("spread")
                        .map(String::as_str)
                        .filter(|s| !s.is_empty());
                    policy_store::set(&svc.meta, copies, spread).map_err(fs_err)?;
                }
                policy_store::set_cache(
                    &svc.meta,
                    req.query.get("read_cache").map(String::as_str),
                    req.query.get("write_cache").map(String::as_str),
                    req.query.get("cache_ttl").and_then(|v| v.parse().ok()),
                )
                .map_err(fs_err)?;
            }
            let p = policy_store::get(&svc.meta).map_err(fs_err)?;
            let req0 = &p.durable[0];
            let copies = match req0.count {
                filestore_core::placement::Count::N(n) => n.to_string(),
                filestore_core::placement::Count::All => "0".into(),
            };
            let show = |c: &Option<filestore_core::placement::CacheSpec>| {
                c.as_ref().map_or("null".to_string(), |s| {
                    json::string(
                        &s.requirement
                            .selector
                            .0
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect::<Vec<_>>()
                            .join(","),
                    )
                })
            };
            Ok(Response::json(
                200,
                json::object(&[
                    ("copies", copies),
                    (
                        "spread",
                        req0.spread.as_deref().map_or("null".into(), json::string),
                    ),
                    ("read_cache", show(&p.read_cache)),
                    ("write_cache", show(&p.write_cache)),
                    (
                        "cache_ttl",
                        p.read_cache
                            .as_ref()
                            .or(p.write_cache.as_ref())
                            .map_or(7 * 24 * 3600, |s| s.ttl.as_secs())
                            .to_string(),
                    ),
                ]),
            ))
        }
        "/api/maintain" => {
            need_post(req)?;
            let msg = match param(req, "task")? {
                "reconcile" => {
                    let r = svc.layer.reconcile().map_err(fs_err)?;
                    format!(
                        "调和：检查 {}，复制 {}，移除 {}，未满足 {}，出错 {}",
                        r.checked, r.copied, r.removed, r.unsatisfied, r.failed
                    )
                }
                "reclaim" => format!("回收了 {} 个 object", svc.layer.reclaim().map_err(fs_err)?),
                "evict" => format!(
                    "淘汰了 {} 份过期的缓存副本",
                    svc.layer.evict_expired().map_err(fs_err)?
                ),
                t @ ("check" | "repair") => {
                    let r = svc.layer.check(t == "repair").map_err(fs_err)?;
                    format!(
                        "核对 {} 份副本：缺失 {}，损坏 {}，没能核对 {}",
                        r.checked,
                        r.missing.len(),
                        r.corrupt.len(),
                        r.unreachable
                    )
                }
                _ => return Err(bad("未知任务")),
            };
            svc.events.lock().unwrap().push(msg.clone());
            Ok(Response::json(
                200,
                json::object(&[("message", json::string(&msg))]),
            ))
        }
        "/api/ls" => {
            let path = param(req, "path")?;
            let ino = resolve(&svc.fs, &ctx, path).map_err(fs_err)?;
            let attr = svc.fs.getattr(ino).map_err(fs_err)?;
            if attr.kind != Kind::Dir {
                return Ok(Response::json(
                    200,
                    json::object(&[("entry", attr_json(path, &attr)), ("entries", "[]".into())]),
                ));
            }
            let mut out = Vec::new();
            let mut after: Option<String> = None;
            loop {
                let page = svc
                    .fs
                    .readdir(&ctx, ino, after.as_deref(), 1000)
                    .map_err(fs_err)?;
                if page.is_empty() {
                    break;
                }
                for e in &page {
                    if e.name == "." || e.name == ".." {
                        continue;
                    }
                    if let Ok(a) = svc.fs.getattr(e.ino) {
                        out.push(attr_json(&e.name, &a));
                    }
                }
                after = page.last().map(|e| e.name.clone());
            }
            Ok(Response::json(
                200,
                json::object(&[
                    ("entry", attr_json(path, &attr)),
                    ("entries", json::array(out)),
                ]),
            ))
        }
        "/api/download" => {
            let path = param(req, "path")?;
            let ino = resolve(&svc.fs, &ctx, path).map_err(fs_err)?;
            let attr = svc.fs.getattr(ino).map_err(fs_err)?;
            if attr.kind != Kind::File {
                return Err(bad("不是普通文件"));
            }
            svc.fs.open(&ctx, ino, true, false).map_err(fs_err)?;
            let data = svc.fs.read(ino, 0, attr.length);
            let _ = svc.fs.close(ino);
            let name = path.rsplit('/').next().unwrap_or("file");
            Ok(Response {
                status: 200,
                content_type: "application/octet-stream".into(),
                extra: vec![(
                    "Content-Disposition".into(),
                    format!("attachment; filename*=UTF-8''{}", encode_name(name)),
                )],
                body: data.map_err(fs_err)?,
                stream: None,
            })
        }
        "/api/upload" => {
            need_post(req)?;
            let path = param(req, "path")?.to_string();
            let (dir, name) = parent_of(&svc.fs, &ctx, &path).map_err(fs_err)?;
            let ino = match svc.fs.lookup(&ctx, dir, &name) {
                Ok(a) => {
                    if param(req, "overwrite").is_err() {
                        return Err((409, "已存在；覆盖需要确认".into()));
                    }
                    a.ino
                }
                Err(_) => {
                    svc.fs
                        .create(&ctx, dir, &name, 0o644, 0o022)
                        .map_err(fs_err)?
                        .ino
                }
            };
            svc.fs.open(&ctx, ino, false, true).map_err(fs_err)?;
            let r = (|| -> Result<(), String> {
                svc.fs
                    .setattr(
                        &ctx,
                        ino,
                        &SetAttr {
                            size: Some(0),
                            ..Default::default()
                        },
                    )
                    .map_err(|e| e.to_string())?;
                let mut off = 0u64;
                let mut buf = vec![0u8; 1 << 20];
                loop {
                    let n = req.body.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    svc.fs
                        .write(&ctx, ino, off, &buf[..n])
                        .map_err(|e| e.to_string())?;
                    off += n as u64;
                }
                svc.fs.flush(ino).map_err(|e| e.to_string())
            })();
            let _ = svc.fs.close(ino);
            r.map_err(fs_err)?;
            Ok(ok())
        }
        "/api/mkdir" => {
            need_post(req)?;
            let (dir, name) = parent_of(&svc.fs, &ctx, param(req, "path")?).map_err(fs_err)?;
            svc.fs
                .mkdir(&ctx, dir, &name, 0o755, 0o022)
                .map_err(fs_err)?;
            Ok(ok())
        }
        "/api/delete" => {
            need_post(req)?;
            let path = param(req, "path")?;
            if path.trim_matches('/').is_empty() {
                return Err(bad("不能删除根目录"));
            }
            let (dir, name) = parent_of(&svc.fs, &ctx, path).map_err(fs_err)?;
            let attr = svc.fs.lookup(&ctx, dir, &name).map_err(fs_err)?;
            if attr.kind == Kind::Dir {
                if param(req, "recursive").is_err() {
                    svc.fs.rmdir(&ctx, dir, &name).map_err(fs_err)?;
                } else {
                    remove_tree(&svc.fs, &ctx, dir, &name, attr.ino).map_err(fs_err)?;
                }
            } else {
                svc.fs.unlink(&ctx, dir, &name).map_err(fs_err)?;
            }
            Ok(ok())
        }
        "/api/rename" => {
            need_post(req)?;
            let (sd, sn) = parent_of(&svc.fs, &ctx, param(req, "from")?).map_err(fs_err)?;
            let (dd, dn) = parent_of(&svc.fs, &ctx, param(req, "to")?).map_err(fs_err)?;
            svc.fs
                .rename(
                    &ctx,
                    sd,
                    &sn,
                    dd,
                    &dn,
                    filestore_core::naming::RenameFlags {
                        no_replace: true,
                        exchange: false,
                    },
                )
                .map_err(fs_err)?;
            Ok(ok())
        }
        _ => Err((404, "not found".into())),
    }
}

fn ok() -> Response {
    Response::json(200, "{\"ok\":true}".into())
}

fn remove_tree(fs: &Fs, ctx: &Ctx, dir: Ino, name: &str, ino: Ino) -> Result<(), String> {
    let mut after: Option<String> = None;
    loop {
        let page = fs
            .readdir(ctx, ino, after.as_deref(), 1000)
            .map_err(|e| e.to_string())?;
        if page.is_empty() {
            break;
        }
        for e in &page {
            if e.name == "." || e.name == ".." {
                continue;
            }
            if e.kind == Kind::Dir {
                remove_tree(fs, ctx, ino, &e.name, e.ino)?;
            } else {
                fs.unlink(ctx, ino, &e.name).map_err(|e| e.to_string())?;
            }
        }
        // 删掉的条目已不在目录里，从头再读。
        after = None;
        if page.iter().all(|e| e.name == "." || e.name == "..") {
            break;
        }
    }
    fs.rmdir(ctx, dir, name).map_err(|e| e.to_string())
}

fn encode_name(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn attr_json(name: &str, a: &Attr) -> String {
    let kind = match a.kind {
        Kind::File => "file",
        Kind::Dir => "dir",
        Kind::Symlink => "symlink",
        Kind::Fifo | Kind::Socket | Kind::CharDev | Kind::BlockDev => "special",
    };
    json::object(&[
        ("name", json::string(name)),
        ("kind", json::string(kind)),
        ("length", a.length.to_string()),
        ("mode", a.mode.to_string()),
        ("mtime", a.mtime.0.to_string()),
        ("nlink", a.nlink.to_string()),
    ])
}

fn status(svc: &Services) -> Response {
    let cache_only = svc.layer.cache_only_objects().unwrap_or_default();
    let (total, free) = svc.layer.capacity();
    let locs = svc.live.locations();
    let online = locs
        .iter()
        .filter(|l| l.observed == Observed::Online)
        .count();
    Response::json(
        200,
        json::object(&[
            ("dirty_bytes", svc.layer.dirty_bytes().to_string()),
            ("cache_only_objects", cache_only.len().to_string()),
            (
                "cache_only_bytes",
                cache_only.iter().map(|(_, s)| *s).sum::<u64>().to_string(),
            ),
            ("locations_total", locs.len().to_string()),
            ("locations_online", online.to_string()),
            ("capacity_total", total.to_string()),
            ("capacity_free", free.to_string()),
            ("root", ROOT.to_string()),
            ("db_path", json::string(&svc.db_path)),
        ]),
    )
}

fn locations_json(svc: &Services) -> String {
    let records = locations::list(&svc.meta).unwrap_or_default();
    let mut out = Vec::new();
    for r in records {
        let health = svc.live.health_of(r.id);
        let occ = locations::occupancy(&svc.meta, &r.name).unwrap_or_default();
        let problem = svc
            .problems
            .iter()
            .find(|(n, _)| *n == r.name)
            .map(|(_, p)| p.clone());
        let (total, free) = health.as_ref().map_or((None, None), |h| h.space());
        let tags: Vec<String> = r
            .tags
            .iter()
            .map(|(k, v)| format!("{}:{}", json::string(k), json::string(v)))
            .collect();
        out.push(json::object(&[
            ("name", json::string(&r.name)),
            ("driver", json::string(&r.driver)),
            ("intent", json::string(locations::intent_name(r.intent))),
            ("tags", format!("{{{}}}", tags.join(","))),
            (
                "online",
                health.as_ref().is_some_and(|h| h.online()).to_string(),
            ),
            ("attached", health.is_some().to_string()),
            ("replicas", occ.replicas.to_string()),
            ("only_copy", occ.only_copy.to_string()),
            ("pending_deletes", occ.pending_deletes.to_string()),
            ("total", json::opt_u64(total)),
            ("free", json::opt_u64(free)),
            (
                "error",
                health
                    .and_then(|h| h.last_error())
                    .or(problem)
                    .map_or("null".into(), |e| json::string(&e)),
            ),
        ]));
    }
    json::array(out)
}
