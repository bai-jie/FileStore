//! 端到端：用真实的命令行进程走一遍创建文件系统、添加位置、blob 读写。

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(db: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_filestore"));
    cmd.arg("--db")
        .arg(db)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.spawn().unwrap();
    if let Some(data) = stdin {
        child.stdin.take().unwrap().write_all(data).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn ok(db: &Path, args: &[&str], stdin: Option<&[u8]>) -> String {
    let out = run(db, args, stdin);
    assert!(
        out.status.success(),
        "{args:?} 失败：{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn create_add_location_write_read_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();

    ok(&db, &["fs", "create", "--tile-size", "1024"], None);
    ok(
        &db,
        &[
            "location",
            "add",
            "disk1",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
        None,
    );
    assert!(ok(&db, &["location", "list"], None).contains("disk1"));

    let id = ok(&db, &["blob", "create"], None).trim().to_string();
    let payload: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
    ok(
        &db,
        &["blob", "write", &id, "--offset", "10"],
        Some(&payload),
    );
    assert_eq!(ok(&db, &["blob", "length", &id], None).trim(), "3010");

    // 另一个进程读到同样的内容。
    let out = run(
        &db,
        &["blob", "read", &id, "--offset", "10", "--length", "3000"],
        None,
    );
    assert!(out.status.success());
    assert_eq!(out.stdout, payload);

    // 截断、删除。
    ok(&db, &["blob", "truncate", &id, "100"], None);
    assert_eq!(ok(&db, &["blob", "length", &id], None).trim(), "100");
    assert!(ok(&db, &["blob", "list"], None).contains(&id));
    ok(&db, &["blob", "delete", &id], None);
    assert!(!ok(&db, &["blob", "list"], None).contains(&id));
    let again = run(&db, &["blob", "length", &id], None);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("不存在"));
}

#[test]
fn clear_errors_for_common_mistakes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    // 没创建就使用。
    let out = run(&db, &["blob", "create"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("fs create"));
    ok(&db, &["fs", "create"], None);
    // 重复创建。
    assert!(!run(&db, &["fs", "create"], None).status.success());
    // 目录已有身份标记时拒绝添加。
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let cfg = format!("path={}", disk.display());
    ok(
        &db,
        &["location", "add", "a", "--driver", "local-dir", "-c", &cfg],
        None,
    );
    let other = dir.path().join("other.db");
    ok(&other, &["fs", "create"], None);
    let out = run(
        &other,
        &["location", "add", "b", "--driver", "local-dir", "-c", &cfg],
        None,
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("身份标记"));
    // 没有存储位置时写入失败，并且说明原因。
    let id = ok(&other, &["blob", "create"], None).trim().to_string();
    let out = run(&other, &["blob", "write", &id], Some(b"x"));
    assert!(!out.status.success());
}
