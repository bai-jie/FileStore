//! 网页里管理挂载：挂载、卸载、列表，以及选挂载点用的服务端目录浏览。
//!
//! 这些操作会在运行服务的这台机器上做事，所以只对“可信的请求”开放：设置了登录
//! （`FILESTORE_AUTH`）并且通过了认证，或者连接本身来自本机。浏览器的文件选择器拿不到真实路径，
//! 也不是服务器上的路径，所以选目录由服务端列出子目录，页面自己画选择框。

use std::path::{Path, PathBuf};

use crate::http::{Request, Response};
use crate::{R, Services, bad, json, need_post, param};

/// 一个挂载。
pub struct MountInfo {
    pub mountpoint: String,
    pub subtree: String,
    pub read_only: bool,
}

/// 由运行服务的程序提供：真正的挂载在它那里完成。
pub trait MountControl: Send + Sync {
    /// 这个版本在这个系统上能不能挂载。
    fn supported(&self) -> bool;
    fn list(&self) -> Vec<MountInfo>;
    fn mount(
        &self,
        mountpoint: &str,
        subtree: &str,
        read_only: bool,
        allow_other: bool,
    ) -> Result<(), String>;
    fn umount(&self, mountpoint: &str) -> Result<(), String>;
}

/// 请求可信吗：设置了登录就已经在入口处验证过了；没有登录时只信本机的连接。
pub fn trusted(req: &Request) -> bool {
    crate::auth_configured() || req.peer_loopback
}

fn need_trusted(req: &Request) -> Result<(), (u16, String)> {
    if trusted(req) {
        Ok(())
    } else {
        Err((
            403,
            "没有设置登录时，只有本机能管理挂载和浏览目录；要从别处使用，请先设置环境变量 FILESTORE_AUTH=用户名:密码"
                .into(),
        ))
    }
}

fn host_name() -> String {
    for k in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(k)
            && !v.is_empty()
        {
            return v;
        }
    }
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_default()
}

/// Windows 上还没被占用的盘符。
fn free_drives() -> Vec<String> {
    if !cfg!(windows) {
        return vec![];
    }
    ('D'..='Z')
        .filter(|c| !Path::new(&format!("{c}:\\")).exists())
        .map(|c| format!("{c}:"))
        .collect()
}

pub fn mounts(svc: &Services, req: &Request) -> R {
    let platform = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };
    let supported = svc.mounts.as_ref().is_some_and(|m| m.supported());
    let allowed = trusted(req);
    let list = match (&svc.mounts, allowed) {
        (Some(m), true) => m.list(),
        _ => vec![],
    };
    let items = list
        .into_iter()
        .map(|m| {
            json::object(&[
                ("mountpoint", json::string(&m.mountpoint)),
                ("subtree", json::string(&m.subtree)),
                ("read_only", m.read_only.to_string()),
            ])
        })
        .collect();
    Ok(Response::json(
        200,
        json::object(&[
            ("supported", supported.to_string()),
            ("allowed", allowed.to_string()),
            ("platform", json::string(platform)),
            ("host", json::string(&host_name())),
            ("mounts", json::array(items)),
            (
                "free_drives",
                json::array(free_drives().iter().map(|d| json::string(d)).collect()),
            ),
        ]),
    ))
}

fn control(svc: &Services) -> Result<&dyn MountControl, (u16, String)> {
    match &svc.mounts {
        Some(m) if m.supported() => Ok(m.as_ref()),
        _ => Err((501, "这个版本在这个系统上还不能挂载".into())),
    }
}

pub fn mount(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let subtree = req.query.get("subtree").map_or("/", String::as_str);
    control(svc)?
        .mount(
            param(req, "mountpoint")?,
            if subtree.is_empty() { "/" } else { subtree },
            req.query.contains_key("read_only"),
            req.query.contains_key("allow_other"),
        )
        .map_err(|e| (409, e))?;
    Ok(crate::ok())
}

pub fn umount(svc: &Services, req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    control(svc)?
        .umount(param(req, "mountpoint")?)
        .map_err(|e| (409, e))?;
    Ok(crate::ok())
}

fn parent_text(p: &Path) -> Option<String> {
    p.parent()
        .filter(|x| !x.as_os_str().is_empty())
        .map(|x| x.display().to_string())
}

/// 列出服务器上一个目录的子目录。不带路径时：Windows 列出盘符，其他系统从用户目录开始。
pub fn browse(req: &Request) -> R {
    need_trusted(req)?;
    let path = req.query.get("path").map_or("", String::as_str);
    if path.is_empty() && cfg!(windows) {
        let drives: Vec<String> = ('A'..='Z')
            .filter(|c| Path::new(&format!("{c}:\\")).exists())
            .map(|c| json::string(&format!("{c}:\\")))
            .collect();
        return Ok(Response::json(
            200,
            json::object(&[
                ("path", json::string("")),
                ("parent", "null".into()),
                ("dirs", json::array(drives)),
                ("empty", "false".into()),
            ]),
        ));
    }
    let start = if path.is_empty() {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"))
    } else {
        PathBuf::from(path)
    };
    if !start.is_absolute() {
        return Err(bad("要写绝对路径"));
    }
    let rd = std::fs::read_dir(&start).map_err(|e| bad(format!("{}：{e}", start.display())))?;
    let mut dirs = Vec::new();
    let mut any = false;
    for e in rd.flatten() {
        any = true;
        let name = e.file_name().to_string_lossy().into_owned();
        // 隐藏的目录不列；符号链接指向目录的也算目录。
        if !name.starts_with('.') && e.path().is_dir() {
            dirs.push(name);
        }
    }
    dirs.sort_by_key(|n| n.to_lowercase());
    Ok(Response::json(
        200,
        json::object(&[
            ("path", json::string(&start.display().to_string())),
            (
                "parent",
                parent_text(&start).map_or("null".into(), |p| json::string(&p)),
            ),
            (
                "dirs",
                json::array(dirs.iter().map(|d| json::string(d)).collect()),
            ),
            ("empty", (!any).to_string()),
        ]),
    ))
}

/// 在服务器上新建一个目录（选挂载点时顺手建）。
pub fn make_dir(req: &Request) -> R {
    need_post(req)?;
    need_trusted(req)?;
    let name = param(req, "name")?;
    if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
        return Err(bad("目录名不能为空，也不能含路径分隔符"));
    }
    let dir = Path::new(param(req, "path")?);
    if !dir.is_absolute() {
        return Err(bad("要写绝对路径"));
    }
    std::fs::create_dir(dir.join(name)).map_err(|e| bad(e.to_string()))?;
    Ok(crate::ok())
}
