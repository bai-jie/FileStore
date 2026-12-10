//! 崩溃测试：服务进程在上传过程中被 SIGKILL，重启后：已经收到“成功”回应的文件必须完整可读，
//! 核对工具不报丢失或损坏，数据库仍然可用。

use std::io::{BufRead, BufReader, Read as _, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn cli(db: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

fn start(db: &Path) -> (Child, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_filestore"))
        .arg("--db")
        .arg(db)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let mut lines = BufReader::new(stderr);
    let addr = loop {
        let mut l = String::new();
        assert!(lines.read_line(&mut l).unwrap() > 0, "服务没有启动");
        if let Some(rest) = l.trim().strip_prefix("网页界面：http://") {
            break rest.trim_end_matches('/').to_string();
        }
    };
    // 继续排空标准错误，免得写满管道把服务堵住。
    std::thread::spawn(move || {
        let mut sink = String::new();
        while lines.read_line(&mut sink).unwrap_or(0) > 0 {
            sink.clear();
        }
    });
    (child, addr)
}

fn http(addr: &str, method: &str, target: &str, body: &[u8]) -> Option<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect(addr).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(20))).ok()?;
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nX-Requested-With: filestore\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(req.as_bytes()).ok()?;
    s.write_all(body).ok()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).ok()?;
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let code = head.split_whitespace().nth(1)?.parse().ok()?;
    Some((code, raw[split + 4..].to_vec()))
}

fn content(i: usize) -> Vec<u8> {
    (0..(3000 + i * 997 % 9000))
        .map(|b| ((b + i) % 251) as u8)
        .collect()
}

#[test]
fn killing_the_server_during_uploads_never_loses_acknowledged_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    assert!(
        cli(&db, &["fs", "create", "--tile-size", "4096"])
            .status
            .success()
    );
    for d in ["d1", "d2"] {
        let p = format!("path={}", dir.path().join(d).display());
        assert!(
            cli(
                &db,
                &["location", "add", d, "--driver", "local-dir", "-c", &p]
            )
            .status
            .success()
        );
    }
    assert!(
        cli(&db, &["fs", "policy", "--copies", "2"])
            .status
            .success()
    );

    let acked: Arc<Mutex<Vec<usize>>> = Arc::default();
    let mut next = 0usize;
    for round in 0..4 {
        let (mut child, addr) = start(&db);
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (a2, acked2) = (addr.clone(), acked.clone());
        let first = next;
        let writer = std::thread::spawn(move || {
            let mut i = first;
            while stop_rx.try_recv().is_err() {
                let r = http(&a2, "POST", &format!("/api/upload?path=/f{i}"), &content(i));
                if matches!(r, Some((200, _))) {
                    acked2.lock().unwrap().push(i);
                } else {
                    break;
                }
                i += 1;
            }
            i
        });
        std::thread::sleep(Duration::from_millis(300 + round * 170));
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = stop_tx.send(());
        next = writer.join().unwrap() + 1;

        // 重启后：确认过的文件都读得回来，内容一致。
        let (mut child, addr) = start(&db);
        for &i in acked.lock().unwrap().iter() {
            let (c, body) =
                http(&addr, "GET", &format!("/api/download?path=/f{i}"), b"").expect("读不到");
            assert_eq!(c, 200, "f{i} 丢了（第 {round} 轮）");
            assert_eq!(body, content(i), "f{i} 内容不对（第 {round} 轮）");
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let out = cli(&db, &["maintain", "check"]);
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(out.status.success(), "{text}");
        assert!(text.contains("丢失 0，损坏 0"), "{text}");
    }
    assert!(!acked.lock().unwrap().is_empty());
}
