//! 端到端：启动 `serve`，用原始 HTTP 请求走一遍网页界面的接口。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

fn cli(db: &Path, args: &[&str]) {
    let st = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "{args:?}");
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http(
    addr: &str,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    let mut req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let code = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, raw[split + 4..].to_vec())
}

const X: (&str, &str) = ("X-Requested-With", "filestore");

#[test]
fn browse_upload_download_delete_and_guard_rails() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    cli(&db, &["fs", "create", "--tile-size", "1024"]);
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

    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    let _server = Server(child);

    let (c, page) = http(&addr, "GET", "/", &[], b"");
    assert_eq!(c, 200);
    assert!(String::from_utf8_lossy(&page).contains("FileStore"));

    // 写请求没带头：拒绝；Host 不是本机：拒绝。
    assert_eq!(http(&addr, "POST", "/api/mkdir?path=/a", &[], b"").0, 403);
    let mut s = TcpStream::connect(&addr).unwrap();
    s.write_all(b"GET /api/status HTTP/1.1\r\nHost: evil.example\r\n\r\n")
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 403"), "{out}");

    assert_eq!(
        http(&addr, "POST", "/api/mkdir?path=/docs", &[X], b"").0,
        200
    );
    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/upload?path=/docs/%E4%B8%AD%20x.bin",
            &[X],
            &payload
        )
        .0,
        200
    );
    // 已存在时需要确认才覆盖。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/upload?path=/docs/%E4%B8%AD%20x.bin",
            &[X],
            b"new"
        )
        .0,
        409
    );
    let (c, listing) = http(&addr, "GET", "/api/ls?path=/docs", &[], b"");
    let listing = String::from_utf8(listing).unwrap();
    assert_eq!(c, 200);
    assert!(
        listing.contains("\"name\":\"中 x.bin\"") && listing.contains("\"length\":\"5000\"")
            || listing.contains("\"length\":5000"),
        "{listing}"
    );
    let (c, body) = http(
        &addr,
        "GET",
        "/api/download?path=/docs/%E4%B8%AD%20x.bin",
        &[],
        b"",
    );
    assert_eq!((c, body), (200, payload));

    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    let loc = String::from_utf8(loc).unwrap();
    assert!(
        loc.contains("\"name\":\"d1\"") && loc.contains("\"online\":true"),
        "{loc}"
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/intent?name=d1&intent=read-only",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/intent?name=d1&intent=bogus",
            &[X],
            b""
        )
        .0,
        400
    );
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    assert!(
        String::from_utf8(loc)
            .unwrap()
            .contains("\"intent\":\"read-only\"")
    );
    // 运行中添加存储位置，立即接入；策略可以读写。
    let disk2 = dir.path().join("disk2");
    std::fs::create_dir(&disk2).unwrap();
    let add = format!(
        "/api/location/add?name=d2&driver=local-dir&config=path%3D{}",
        disk2.display()
    );
    assert_eq!(http(&addr, "POST", &add, &[X], b"").0, 200);
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    let loc = String::from_utf8(loc).unwrap();
    assert!(
        loc.contains("\"name\":\"d2\"") && loc.contains("\"attached\":true"),
        "{loc}"
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/add?name=d2&driver=local-dir&config=path%3Dx",
            &[X],
            b""
        )
        .0,
        400
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/policy?copies=2&write_cache=tier%3Dssd",
            &[X],
            b""
        )
        .0,
        200
    );
    let (_, pol) = http(&addr, "GET", "/api/policy", &[], b"");
    let pol = String::from_utf8(pol).unwrap();
    assert!(
        pol.contains("\"copies\":2") && pol.contains("\"write_cache\":\"tier=ssd\""),
        "{pol}"
    );
    // 空的、已排空的位置可以直接移除；使用中的需要 force。
    let (c, _) = http(&addr, "POST", "/api/location/remove?name=d2", &[X], b"");
    assert_eq!(c, 409);
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/location/intent?name=d2&intent=draining",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(
        http(&addr, "POST", "/api/location/remove?name=d2", &[X], b"").0,
        200
    );
    let (_, loc) = http(&addr, "GET", "/api/locations", &[], b"");
    assert!(!String::from_utf8(loc).unwrap().contains("\"name\":\"d2\""));
    assert_eq!(
        http(&addr, "POST", "/api/policy?copies=0", &[X], b"").0,
        400
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/policy?copies=1&write_cache=",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(
        http(&addr, "POST", "/api/maintain?task=check", &[X], b"").0,
        200
    );

    // 非空目录：不带 recursive 删不掉，带了才删。
    assert_eq!(
        http(&addr, "POST", "/api/delete?path=/docs", &[X], b"").0,
        409
    );
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/delete?path=/docs&recursive=1",
            &[X],
            b""
        )
        .0,
        200
    );
    assert_eq!(http(&addr, "GET", "/api/ls?path=/docs", &[], b"").0, 404);
    assert_eq!(http(&addr, "POST", "/api/delete?path=/", &[X], b"").0, 400);
}

#[test]
fn serve_without_a_filesystem_offers_creating_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fresh.db");
    // 创建完成后服务要在同一个地址上重新起来，所以先挑一个空闲端口。
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", &addr])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let _server = Server(child);
    loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if l.contains("请在浏览器打开") {
            break;
        }
    }
    std::thread::spawn(move || for _ in lines.lines() {});

    let (c, body) = http(&addr, "GET", "/api/setup", &[], b"");
    assert_eq!(c, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("\"needed\":true"), "{body}");
    assert!(
        body.contains("\"can_choose_path\":true") && body.contains("fresh.db"),
        "{body}"
    );
    assert_eq!(http(&addr, "GET", "/", &[], b"").0, 200);
    // 创建之前其他接口都不可用，创建本身要带防跨站头、参数要合法。
    assert_eq!(http(&addr, "GET", "/api/status", &[], b"").0, 503);
    assert_eq!(
        http(&addr, "POST", "/api/setup/create?tile_size=4096", &[], b"").0,
        403
    );
    assert_eq!(
        http(&addr, "POST", "/api/setup/create?tile_size=0", &[X], b"").0,
        400
    );
    assert!(!db.exists());

    // 路径要写成绝对路径；已存在的文件不会被覆盖。
    assert_eq!(
        http(
            &addr,
            "POST",
            "/api/setup/create?tile_size=4096&path=rel.db",
            &[X],
            b""
        )
        .0,
        500
    );
    let existing = dir.path().join("existing.db");
    std::fs::write(&existing, b"x").unwrap();
    let target = format!(
        "/api/setup/create?tile_size=4096&path={}",
        existing.display()
    );
    assert_eq!(http(&addr, "POST", &target, &[X], b"").0, 500);
    assert_eq!(std::fs::read(&existing).unwrap(), b"x");
    assert_eq!(
        http(&addr, "POST", "/api/setup/create?tile_size=4096", &[X], b"").0,
        200
    );
    // 换成正常服务后 needed 变成 false，其他接口可用。
    let mut ready = false;
    for _ in 0..100 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        if let Ok(mut s) = TcpStream::connect(&addr) {
            let _ =
                s.write_all(format!("GET /api/setup HTTP/1.1\r\nHost: {addr}\r\n\r\n").as_bytes());
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            if out.contains("\"needed\":false") {
                ready = true;
                break;
            }
        }
    }
    assert!(ready, "创建之后服务没有换成正常模式");
    assert_eq!(http(&addr, "GET", "/api/status", &[], b"").0, 200);
    assert!(db.exists());
}

/// serve 在运行时独占着存储位置：只动元数据的命令照常可用，要读写文件内容的命令
/// 说明原因后失败，查看状态的命令如实显示被占用。
#[test]
fn commands_coexist_with_a_running_serve() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    cli(&db, &["fs", "create", "--tile-size", "1024"]);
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(&db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let server = Server(child);
    let web_addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0);
        if let Some(rest) = l.strip_prefix("网页界面：http://") {
            break rest.trim().trim_end_matches('/').to_string();
        }
    };
    std::thread::spawn(move || for _ in lines.lines() {});

    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .output()
            .unwrap()
    };
    let text = |o: &std::process::Output| {
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    // 只读元数据，以及位置和策略的设置：成功，而且没有任何警告。
    for args in [
        &["blob", "list"][..],
        &["file", "ls", "/"],
        &["file", "stat", "/"],
        &["location", "list"],
        &["location", "rename", "d1", "disk1"],
        &["fs", "info"],
        &["fs", "policy"],
        &["metadata", "verify"],
    ] {
        let o = run(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        assert!(!text(&o).contains("警告"), "{args:?}: {}", text(&o));
    }
    // 文件和 blob 命令转给运行中的 serve 执行：内容、输出和结果都和直接执行一样。
    let run_in = |args: &[&str], input: &[u8]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_filestore"))
            .arg("--db")
            .arg(&db)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        c.wait_with_output().unwrap()
    };
    let o = run(&["file", "mkdir", "/docs"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run_in(&["file", "put", "/docs/a.txt"], b"hello through serve");
    assert!(o.status.success(), "{}", text(&o));
    let local = dir.path().join("local.bin");
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&local, &big).unwrap();
    let o = run(&[
        "file",
        "put",
        "/docs/big.bin",
        "--file",
        local.to_str().unwrap(),
    ]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run(&["file", "cat", "/docs/a.txt"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(o.stdout, b"hello through serve");
    let o = run(&["file", "cat", "/docs/big.bin"]);
    assert!(
        o.status.success() && o.stdout == big,
        "{:?} {} {}",
        o.status,
        o.stdout.len(),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(text(&run(&["file", "ls", "/docs"])).contains("a.txt"));
    // 同一个 serve 的 WebDAV 立即看到命令行写入的内容。
    let (c, body) = http(&web_addr, "GET", "/dav/docs/a.txt", &[], b"");
    assert_eq!((c, body.as_slice()), (200, &b"hello through serve"[..]));
    let o = run(&["file", "rm", "/nothing"]);
    assert!(!o.status.success());
    assert!(text(&o).contains("错误"), "{}", text(&o));
    let id = String::from_utf8(run(&["blob", "create"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    assert!(
        run_in(&["blob", "write", &id], b"blob data")
            .status
            .success()
    );
    assert_eq!(run(&["blob", "read", &id]).stdout, b"blob data");
    let saved = dir.path().join("saved.bin");
    assert!(
        run(&["blob", "read", &id, "--out", saved.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(std::fs::read(&saved).unwrap(), b"blob data");
    // 连接信息只有本人能读；令牌不对的连接被拒绝，什么也执行不了。
    let ep = dir.path().join("fs.db.daemon.addr");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&ep).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let text_ep = std::fs::read_to_string(&ep).unwrap();
    let cmd_addr = text_ep.split(' ').next().unwrap();
    let mut c = TcpStream::connect(cmd_addr).unwrap();
    c.write_all(b"FILESTORE-CLI 1 wrong\n").unwrap();
    let mut reply = Vec::new();
    c.read_to_end(&mut reply).unwrap();
    assert!(String::from_utf8_lossy(&reply).contains("令牌不对"));
    // 其他会改动数据的命令不能转发，说明原因。
    for args in [
        &["location", "remove", "disk1"][..],
        &["maintain", "reconcile"],
        &["maintain", "reclaim"],
    ] {
        let o = run(args);
        assert!(!o.status.success(), "{args:?}");
        assert!(
            text(&o).contains("serve 或 mount 正在使用"),
            "{args:?}: {}",
            text(&o)
        );
    }
    // 查看状态：成功，并说明这个位置被占用。
    for args in [&["location", "status"][..], &["maintain", "status"]] {
        let o = run(args);
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        assert!(
            text(&o).contains("正被另一个实例使用"),
            "{args:?}: {}",
            text(&o)
        );
    }
    // 第二个 serve 起不来，而不是带着残缺的视图运行。
    let o = run(&["serve", "--listen", "127.0.0.1:0"]);
    assert!(!o.status.success());
    assert!(
        text(&o).contains("正被另一个 filestore 实例使用"),
        "{}",
        text(&o)
    );
    // serve 停掉之后一切恢复。
    drop(server);
    assert!(run(&["file", "mkdir", "/after"]).status.success());
    assert!(
        run_in(&["file", "put", "/after/a.txt"], b"direct")
            .status
            .success()
    );
    assert_eq!(run(&["file", "cat", "/after/a.txt"]).stdout, b"direct");
    // 进程是被强行结束的，留下的连接信息过期了，但不影响上面的直接执行：以锁为准。
}
