#![cfg(target_os = "linux")] // 真实挂载测试只在 Linux 上跑；macOS 的 macFUSE 需要手动批准内核扩展。
//! 真实挂载：需要 /dev/fuse 和 fusermount3，没有就跳过。

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn fuse_available() -> bool {
    Path::new("/dev/fuse").exists()
        && Command::new("fusermount3")
            .arg("-V")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

fn cli(db: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}：{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn mount(db: &Path, mnt: &Path) -> Child {
    let child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .arg("mount")
        .arg(mnt)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !is_mounted(mnt) {
        assert!(start.elapsed() < Duration::from_secs(10), "挂载超时");
        std::thread::sleep(Duration::from_millis(50));
    }
    child
}

fn is_mounted(mnt: &Path) -> bool {
    std::fs::read_to_string("/proc/self/mountinfo")
        .map(|s| {
            s.lines()
                .any(|l| l.contains(mnt.to_str().unwrap()) && l.contains("fuse.filestore"))
        })
        .unwrap_or(false)
}

fn unmount(mnt: &Path, mut child: Child) {
    let st = Command::new("fusermount3")
        .arg("-u")
        .arg(mnt)
        .status()
        .unwrap();
    assert!(st.success());
    let status = child.wait().unwrap();
    assert!(status.success(), "挂载进程应正常退出");
}

#[test]
fn a_mounted_filesystem_behaves_like_one_and_keeps_data_across_remounts() {
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let mnt = dir.path().join("mnt");
    std::fs::create_dir(&mnt).unwrap();
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    cli(&db, &["fs", "create", "--tile-size", "1048576"]);
    for d in ["d1", "d2"] {
        let path = format!("path={}", dir.path().join(d).display());
        cli(
            &db,
            &["location", "add", d, "--driver", "local-dir", "-c", &path],
        );
    }
    cli(&db, &["fs", "policy", "--copies", "2"]);

    let child = mount(&db, &mnt);
    let payload: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::create_dir_all(mnt.join("a/b")).unwrap();
    std::fs::write(mnt.join("a/b/big"), &payload).unwrap();
    std::fs::write(mnt.join("a/small"), b"hello").unwrap();
    std::fs::hard_link(mnt.join("a/small"), mnt.join("a/hard")).unwrap();
    std::os::unix::fs::symlink("small", mnt.join("a/sym")).unwrap();
    std::fs::rename(mnt.join("a/small"), mnt.join("a/b/moved")).unwrap();
    assert_eq!(std::fs::read(mnt.join("a/b/big")).unwrap(), payload);
    assert_eq!(std::fs::read(mnt.join("a/hard")).unwrap(), b"hello");
    assert_eq!(
        std::fs::read_link(mnt.join("a/sym")).unwrap().to_str(),
        Some("small")
    );
    let mut names: Vec<_> = std::fs::read_dir(mnt.join("a"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["b", "hard", "sym"]);
    // 删除仍被打开的文件：数据保持到关闭。
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = std::fs::File::open(mnt.join("a/b/big")).unwrap();
        std::fs::remove_file(mnt.join("a/b/big")).unwrap();
        f.seek(SeekFrom::Start(2_999_990)).unwrap();
        let mut tail = vec![0u8; 10];
        f.read_exact(&mut tail).unwrap();
        assert_eq!(tail, payload[2_999_990..]);
    }
    assert!(!mnt.join("a/b/big").exists());
    unmount(&mnt, child);

    // 重新挂载：内容还在；两块盘各有一份。
    let child = mount(&db, &mnt);
    assert_eq!(std::fs::read(mnt.join("a/b/moved")).unwrap(), b"hello");
    assert_eq!(std::fs::read(mnt.join("a/hard")).unwrap(), b"hello");
    unmount(&mnt, child);
    let count = |d: &str| {
        let mut n = 0;
        let mut stack = vec![dir.path().join(d).join("objects")];
        while let Some(p) = stack.pop() {
            for e in std::fs::read_dir(p).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                }
            }
        }
        n
    };
    assert_eq!(count("d1"), count("d2"));
    assert!(count("d1") >= 1);
}

/// 一个运行中的 serve 同时挂载多个目录：整个文件系统、两个不同的子目录（其中一个只读），
/// 和网页并存；命令行向它发出挂载、卸载和列表请求，外部卸载后列表以实际状态为准。
#[test]
fn one_running_service_hosts_several_mounts_at_once() {
    use std::io::{BufRead, BufReader, Read, Write};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    cli(&db, &["fs", "create", "--tile-size", "4096"]);
    cli(
        &db,
        &[
            "location",
            "add",
            "d1",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
    );
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let out = |o: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };

    // 测试中途失败时也要让 serve 退出（它会先卸载），否则挂载会一直留着。
    struct Stop(Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-INT", &self.0.id().to_string()])
                .status();
            let start = Instant::now();
            while self.0.try_wait().ok().flatten().is_none() {
                if start.elapsed() > Duration::from_secs(10) {
                    let _ = self.0.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let mut serve = Stop(
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["serve", "--listen", "127.0.0.1:0"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut lines = BufReader::new(serve.0.stderr.take().unwrap());
    let web = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "serve 没有起来");
        if let Some(rest) = l.strip_prefix("网页界面：http://") {
            break rest.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});

    assert!(out(&run(&["mounts"])).contains("没有挂载"));
    for d in ["/a", "/b"] {
        assert!(run(&["file", "mkdir", d]).status.success());
        // 命令行建的目录属于超级用户；放开权限，普通用户才能在挂载里写。
        assert!(run(&["file", "chmod", "777", d]).status.success());
    }
    let put = |path: &str, data: &[u8]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(["file", "put", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(data).unwrap();
        assert!(c.wait().unwrap().success());
    };
    put("/a/x.txt", b"in a");
    put("/b/z.txt", b"in b");

    let (m1, m2, m3) = (
        dir.path().join("m1"),
        dir.path().join("m2"),
        dir.path().join("m3"),
    );
    for m in [&m1, &m2, &m3] {
        std::fs::create_dir(m).unwrap();
    }
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let o = run(&["mount", &s(&m1), "--subtree", "/a"]);
    assert!(o.status.success(), "{}", out(&o));
    let o = run(&["mount", &s(&m2), "--subtree", "/b", "--read-only"]);
    assert!(o.status.success(), "{}", out(&o));
    let o = run(&["mount", &s(&m3)]);
    assert!(o.status.success(), "{}", out(&o));
    // 重复挂载同一个目录被拒绝；子树不存在被拒绝。
    assert!(!run(&["mount", &s(&m1)]).status.success());
    assert!(
        !run(&["mount", &s(&m2), "--subtree", "/nope"])
            .status
            .success()
    );

    let listed = out(&run(&["mounts"]));
    assert_eq!(listed.lines().count(), 3, "{listed}");
    assert!(listed.contains("只读"), "{listed}");

    // 子树挂载只看到那个目录，且它就是根。
    let mut names: Vec<_> = std::fs::read_dir(&m1)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["x.txt"]);
    assert_eq!(std::fs::read(m1.join("x.txt")).unwrap(), b"in a");
    assert_eq!(std::fs::read(m2.join("z.txt")).unwrap(), b"in b");
    assert_eq!(std::fs::read(m3.join("a/x.txt")).unwrap(), b"in a");
    // 在一个挂载里写，另一个挂载、命令行、网页立刻看到。
    std::fs::write(m1.join("y.txt"), b"written via m1").unwrap();
    assert_eq!(
        std::fs::read(m3.join("a/y.txt")).unwrap(),
        b"written via m1"
    );
    assert_eq!(run(&["file", "cat", "/a/y.txt"]).stdout, b"written via m1");
    // 只读挂载不能写。
    assert!(std::fs::write(m2.join("new.txt"), b"x").is_err());
    // 挂载和网页同时在。
    let mut c = std::net::TcpStream::connect(&web).unwrap();
    c.write_all(b"GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut reply = String::new();
    c.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");

    // 卸载其中一个；卸载没挂过的报错。
    let o = run(&["umount", &s(&m1)]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(!is_mounted(&m1));
    assert!(!run(&["umount", &s(&m1)]).status.success());
    assert_eq!(out(&run(&["mounts"])).lines().count(), 2);
    // 有程序在里面时卸不掉，说明原因，挂载保持原样。
    let busy = Command::new("sleep").arg("30").current_dir(&m3).spawn();
    let mut busy = busy.unwrap();
    let o = run(&["umount", &s(&m3)]);
    assert!(
        !o.status.success() && out(&o).contains("卸载"),
        "{}",
        out(&o)
    );
    assert!(is_mounted(&m3));
    busy.kill().unwrap();
    busy.wait().unwrap();
    // 用户在外面卸载：列表以实际状态为准。
    assert!(
        Command::new("fusermount3")
            .arg("-u")
            .arg(&m2)
            .status()
            .unwrap()
            .success()
    );
    // 刚挂上的几秒内不判断挂载是否还在，所以等一会儿再看。
    let start = Instant::now();
    loop {
        let listed = out(&run(&["mounts"]));
        if listed.lines().count() == 1 {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{listed}");
        std::thread::sleep(Duration::from_millis(300));
    }

    // 正常退出时卸载剩下的，数据都在。
    assert!(
        Command::new("kill")
            .args(["-INT", &serve.0.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    assert!(serve.0.wait().unwrap().success());
    assert!(!is_mounted(&m3));
    assert_eq!(run(&["file", "cat", "/a/y.txt"]).stdout, b"written via m1");
}

fn http(addr: &str, method: &str, path: &str, extra: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(
        c,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nX-Requested-With: filestore\r\nConnection: close\r\nContent-Length: 0\r\n{extra}\r\n"
    )
    .unwrap();
    let mut reply = String::new();
    c.read_to_string(&mut reply).unwrap();
    let code = reply[9..12].parse().unwrap();
    let body = reply.split_once("\r\n\r\n").map_or("", |x| x.1).to_string();
    (code, body)
}

/// 网页接口：挂载、卸载、列表和服务器目录浏览；设置了登录后，没有认证的请求被拒绝。
#[test]
fn the_web_api_manages_mounts_and_browses_directories() {
    use std::io::{BufRead, BufReader};
    if !fuse_available() {
        eprintln!("没有 FUSE，跳过");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    cli(&db, &["fs", "create", "--tile-size", "4096"]);
    cli(
        &db,
        &[
            "location",
            "add",
            "d1",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
    );
    cli(&db, &["file", "mkdir", "/docs"]);
    let mut serve = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("FILESTORE_AUTH", "me:secret")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(serve.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if let Some(r) = l.strip_prefix("网页界面：http://") {
            break r.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});
    struct Stop(Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-INT", &self.0.id().to_string()])
                .status();
            let start = Instant::now();
            while self.0.try_wait().ok().flatten().is_none() {
                if start.elapsed() > Duration::from_secs(10) {
                    let _ = self.0.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    let _stop = Stop(serve);
    let auth = "Authorization: Basic bWU6c2VjcmV0\r\n"; // me:secret

    // 设置了登录：没有认证的请求被拒绝。
    assert_eq!(http(&addr, "GET", "/api/mounts", "").0, 401);
    assert_eq!(http(&addr, "GET", "/api/browse", "").0, 401);
    let (c, body) = http(&addr, "GET", "/api/mounts", auth);
    assert_eq!(c, 200, "{body}");
    assert!(
        body.contains("\"supported\":true") && body.contains("\"allowed\":true"),
        "{body}"
    );
    assert!(body.contains("\"mounts\":[]"), "{body}");

    // 浏览：列出子目录，不列文件和隐藏目录；能新建目录。
    let root = dir.path().display().to_string();
    std::fs::create_dir(dir.path().join(".hidden")).unwrap();
    std::fs::write(dir.path().join("afile"), b"x").unwrap();
    let (c, body) = http(&addr, "GET", &format!("/api/browse?path={root}"), auth);
    assert_eq!(c, 200, "{body}");
    assert!(
        body.contains("\"disk\"") && !body.contains("afile") && !body.contains(".hidden"),
        "{body}"
    );
    assert_eq!(http(&addr, "GET", "/api/browse?path=relative", auth).0, 400);
    let m1 = dir.path().join("m1");
    assert_eq!(
        http(
            &addr,
            "POST",
            &format!("/api/browse/mkdir?path={root}&name=m1"),
            auth
        )
        .0,
        200
    );
    assert!(m1.is_dir());
    assert_eq!(
        http(
            &addr,
            "POST",
            &format!("/api/browse/mkdir?path={root}&name=..%2Fx"),
            auth
        )
        .0,
        400
    );

    // 挂载一个子目录、只读；列表里出现；卸载后消失。
    let q = format!(
        "/api/mounts/mount?mountpoint={}&subtree=/docs&read_only=1",
        m1.display()
    );
    let (c, body) = http(&addr, "POST", &q, auth);
    assert_eq!(c, 200, "{body}");
    assert!(is_mounted(&m1));
    let (_, body) = http(&addr, "GET", "/api/mounts", auth);
    assert!(
        body.contains("/docs") && body.contains("\"read_only\":true"),
        "{body}"
    );
    // 同一个目录不能挂两次；不存在的子树被拒绝；缺少认证头的变更请求被拒绝。
    assert_eq!(http(&addr, "POST", &q, auth).0, 409);
    let bad = format!(
        "/api/mounts/mount?mountpoint={}&subtree=/nope",
        dir.path().join("m2").display()
    );
    std::fs::create_dir(dir.path().join("m2")).unwrap();
    assert_eq!(http(&addr, "POST", &bad, auth).0, 409);
    assert_eq!(http(&addr, "POST", &q, "").0, 401);
    // 挂载点不是空目录被拒绝（挂上去会盖住里面原来的东西）。
    std::fs::write(dir.path().join("m2").join("keep"), b"x").unwrap();
    let full = format!(
        "/api/mounts/mount?mountpoint={}",
        dir.path().join("m2").display()
    );
    let (c, body) = http(&addr, "POST", &full, auth);
    assert_eq!(c, 409, "{body}");
    assert!(body.contains("不是空目录"), "{body}");

    let u = format!("/api/mounts/umount?mountpoint={}", m1.display());
    assert_eq!(http(&addr, "POST", &u, auth).0, 200);
    assert!(!is_mounted(&m1));
    let (_, body) = http(&addr, "GET", "/api/mounts", auth);
    assert!(body.contains("\"mounts\":[]"), "{body}");
    assert_eq!(http(&addr, "POST", &u, auth).0, 409);
}
