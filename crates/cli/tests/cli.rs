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

fn count_objects(dir: &Path) -> usize {
    fn walk(p: &Path, n: &mut usize) {
        for e in std::fs::read_dir(p).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), n);
            } else {
                *n += 1;
            }
        }
    }
    let mut n = 0;
    walk(&dir.join("objects"), &mut n);
    n
}

#[test]
fn replicas_follow_the_policy_and_survive_losing_a_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    let disks: Vec<_> = (0..2)
        .map(|i| dir.path().join(format!("disk{i}")))
        .collect();
    ok(&db, &["fs", "create", "--tile-size", "1024"], None);
    for (i, d) in disks.iter().enumerate() {
        std::fs::create_dir(d).unwrap();
        ok(
            &db,
            &[
                "location",
                "add",
                &format!("d{i}"),
                "--driver",
                "local-dir",
                "-c",
                &format!("path={}", d.display()),
            ],
            None,
        );
        ok(
            &db,
            &[
                "location",
                "set",
                &format!("d{i}"),
                "--tag",
                &format!("disk={i}"),
            ],
            None,
        );
    }
    assert!(ok(&db, &["location", "list"], None).contains("disk=1"));

    let status = ok(&db, &["location", "status"], None);
    assert!(
        status.contains("d0") && status.contains("d1") && status.contains("在线"),
        "{status}"
    );

    // 默认一份。
    let id = ok(&db, &["blob", "create"], None).trim().to_string();
    let payload: Vec<u8> = (0..2500u32).map(|i| (i % 253) as u8).collect();
    ok(&db, &["blob", "write", &id], Some(&payload));
    let before: usize = disks.iter().map(|d| count_objects(d)).sum();
    assert!(before >= 3);

    // 改成两份分散在不同的盘，调和后每块盘上都有全部 object。
    ok(
        &db,
        &["fs", "policy", "--copies", "2", "--spread", "disk"],
        None,
    );
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("未满足 0"), "{out}");
    assert_eq!(count_objects(&disks[0]), before);
    assert_eq!(count_objects(&disks[1]), before);

    // 把一块盘的 object 全部删掉（模拟盘坏了又换了块空的）：读取回退到另一块盘，内容正确。
    std::fs::remove_dir_all(disks[0].join("objects")).unwrap();
    std::fs::create_dir(disks[0].join("objects")).unwrap();
    let got = run(&db, &["blob", "read", &id], None);
    assert!(
        got.status.success(),
        "{}",
        String::from_utf8_lossy(&got.stderr)
    );
    assert_eq!(got.stdout, payload);

    // 元数据仍然记着这些副本，调和器不会发现它们丢了：发现物理文件丢失是检查工具的事。
    let out = ok(&db, &["maintain", "reconcile"], None);
    assert!(out.contains("复制 0"), "{out}");
}

#[test]
fn files_and_directories_by_path() {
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
            "d",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
        None,
    );
    ok(&db, &["file", "mkdir", "-p", "/docs/2026"], None);
    let payload: Vec<u8> = (0..5000u32).map(|i| (i % 249) as u8).collect();
    ok(
        &db,
        &["file", "put", "/docs/2026/report.bin"],
        Some(&payload),
    );
    let got = run(&db, &["file", "cat", "/docs/2026/report.bin"], None);
    assert!(got.status.success());
    assert_eq!(got.stdout, payload);
    assert!(ok(&db, &["file", "ls", "/docs/2026"], None).contains("report.bin"));

    // 改名、硬链接、符号链接，跨进程保持。
    ok(
        &db,
        &["file", "mv", "/docs/2026/report.bin", "/docs/final.bin"],
        None,
    );
    ok(
        &db,
        &["file", "ln", "/docs/final.bin", "/docs/again.bin"],
        None,
    );
    ok(
        &db,
        &["file", "ln", "-s", "/docs/final.bin", "/docs/sym"],
        None,
    );
    let ls = ok(&db, &["file", "ls", "/docs"], None);
    assert!(ls.contains("sym -> /docs/final.bin"), "{ls}");
    assert!(
        ok(&db, &["file", "stat", "/docs/final.bin"], None).contains("  2 "),
        "两个名字，链接数 2"
    );
    ok(
        &db,
        &[
            "file",
            "xattr",
            "set",
            "/docs/final.bin",
            "user.tag",
            "keep",
        ],
        None,
    );
    assert_eq!(
        ok(
            &db,
            &["file", "xattr", "get", "/docs/final.bin", "user.tag"],
            None
        )
        .trim(),
        "keep"
    );

    // 删掉一个名字内容仍在；删光后 blob 被回收。
    ok(&db, &["file", "rm", "/docs/final.bin"], None);
    assert_eq!(
        run(&db, &["file", "cat", "/docs/again.bin"], None).stdout,
        payload
    );
    assert!(
        !run(&db, &["file", "rmdir", "/docs"], None).status.success(),
        "非空目录不能删"
    );
    ok(&db, &["file", "rm", "/docs/again.bin"], None);
    assert!(ok(&db, &["blob", "list"], None).trim().is_empty());
    let bad = run(&db, &["file", "cat", "/nope"], None);
    assert!(!bad.status.success());
}

#[test]
fn backup_and_restore_round_trip() {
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
            "d1",
            "--driver",
            "local-dir",
            "-c",
            &format!("path={}", disk.display()),
        ],
        None,
    );
    ok(&db, &["file", "put", "/a.txt"], Some(b"hello backup"));

    let bak = dir.path().join("fs.bak");
    let msg = ok(&db, &["metadata", "backup", bak.to_str().unwrap()], None);
    assert!(msg.contains("不含文件内容"), "{msg}");
    assert!(ok(&db, &["metadata", "verify"], None).contains("完整"));
    assert_eq!(
        ok(&db, &["metadata", "path"], None).trim(),
        db.to_str().unwrap()
    );
    // 不覆盖已有的备份。
    assert!(
        !run(&db, &["metadata", "backup", bak.to_str().unwrap()], None)
            .status
            .success()
    );
    // 备份之后的改动不在备份里。
    ok(&db, &["file", "put", "/b.txt"], Some(b"later"));

    let restored = dir.path().join("restored.db");
    ok(
        &restored,
        &["metadata", "restore", bak.to_str().unwrap()],
        None,
    );
    assert_eq!(
        ok(&restored, &["file", "cat", "/a.txt"], None),
        "hello backup"
    );
    assert!(
        !run(&restored, &["file", "cat", "/b.txt"], None)
            .status
            .success()
    );
    // 目标已存在时拒绝恢复；不是元数据库的文件拒绝恢复。
    assert!(
        !run(
            &restored,
            &["metadata", "restore", bak.to_str().unwrap()],
            None
        )
        .status
        .success()
    );
    let junk = dir.path().join("junk");
    std::fs::write(&junk, b"not a database at all, just text").unwrap();
    let other = dir.path().join("other.db");
    assert!(
        !run(
            &other,
            &["metadata", "restore", junk.to_str().unwrap()],
            None
        )
        .status
        .success()
    );
    assert!(!other.exists());
}

#[test]
fn draining_moves_data_off_a_location_and_removal_is_guarded() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    let add = |n: &str| {
        let p = format!("path={}", dir.path().join(n).display());
        ok(
            &db,
            &["location", "add", n, "--driver", "local-dir", "-c", &p],
            None,
        );
    };
    ok(&db, &["fs", "create", "--tile-size", "1024"], None);
    add("d1");
    ok(&db, &["file", "put", "/a.txt"], Some(b"drain me"));
    add("d2");

    let usage = ok(&db, &["location", "usage", "d1"], None);
    assert!(
        usage.contains("副本 1，其中只有这一份的 object 1"),
        "{usage}"
    );
    // 还在使用中：拒绝移除。
    assert!(
        !run(&db, &["location", "remove", "d1"], None)
            .status
            .success()
    );

    ok(
        &db,
        &["location", "set", "d1", "--intent", "draining"],
        None,
    );
    // 排空前这里的数据是唯一副本：仍然拒绝。
    let out = run(&db, &["location", "remove", "d1"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("先排空"));

    ok(&db, &["maintain", "reconcile"], None);
    let usage = ok(&db, &["location", "usage", "d1"], None);
    assert!(usage.contains("副本 0"), "{usage}");
    assert!(usage.contains("等待删除的文件 1"), "{usage}");
    // 副本已经搬走，但物理文件要等宽限期后回收：普通移除仍然拒绝。
    let out = run(&db, &["location", "remove", "d1"], None);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("等待删除"));
    // 强制移除不丢数据（副本在 d2 上）。
    let msg = ok(&db, &["location", "remove", "d1", "--force"], None);
    assert!(!msg.contains("读不到"), "{msg}");
    assert_eq!(ok(&db, &["file", "cat", "/a.txt"], None), "drain me");
    let list = ok(&db, &["location", "list"], None);
    assert!(
        !list
            .lines()
            .any(|l| l.contains("  d1 ") || l.starts_with("d1")),
        "{list}"
    );
    assert!(list.contains("d2"));
}

#[test]
fn policy_is_shown_and_locations_can_be_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
        let p = format!("path={}", dir.path().join(d).display());
        if d == "d1" {
            ok(&db, &["fs", "create"], None);
        }
        ok(
            &db,
            &["location", "add", d, "--driver", "local-dir", "-c", &p],
            None,
        );
    }
    assert!(ok(&db, &["fs", "policy"], None).contains("副本 1"));
    ok(&db, &["fs", "policy", "--copies", "2"], None);
    assert!(ok(&db, &["fs", "policy"], None).contains("副本 2"));

    ok(&db, &["location", "rename", "d1", "ssd"], None);
    let list = ok(&db, &["location", "list"], None);
    assert!(list.contains("ssd") && !list.contains(" d1 "), "{list}");
    // 重名和不存在都拒绝。
    assert!(
        !run(&db, &["location", "rename", "ssd", "d2"], None)
            .status
            .success()
    );
    assert!(
        !run(&db, &["location", "rename", "nope", "x"], None)
            .status
            .success()
    );
}

#[test]
fn maintain_status_points_at_what_needs_doing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("fs.db");
    for d in ["d1", "d2"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    ok(&db, &["fs", "create", "--tile-size", "1024"], None);
    let add = |n: &str| {
        let p = format!("path={}", dir.path().join(n).display());
        ok(
            &db,
            &["location", "add", n, "--driver", "local-dir", "-c", &p],
            None,
        );
    };
    add("d1");
    ok(&db, &["file", "put", "/a.txt"], Some(b"status"));
    let s = ok(&db, &["maintain", "status"], None);
    assert!(
        s.contains("1 个 object") && s.contains("没有待处理的事"),
        "{s}"
    );

    // 策略要两份，但只有一个位置：副本不足。
    ok(&db, &["fs", "policy", "--copies", "2"], None);
    let s = ok(&db, &["maintain", "status"], None);
    assert!(s.contains("1 个 object 的副本不足"), "{s}");
    add("d2");
    ok(&db, &["maintain", "reconcile"], None);
    let s = ok(&db, &["maintain", "status"], None);
    assert!(s.contains("没有待处理的事"), "{s}");
}

/// 不带 --db 时用各平台的默认位置；只有创建命令会建出它。
#[cfg(target_os = "linux")]
#[test]
fn default_database_location_is_used_without_db() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_filestore"))
            .args(args)
            .env("HOME", home.path())
            .env_remove("XDG_DATA_HOME")
            .env_remove("FILESTORE_DB")
            .output()
            .unwrap()
    };
    let default = home.path().join(".local/share/filestore/fs.db");
    // 其他命令不会悄悄建出一个空文件系统。
    let out = run(&["fs", "info"]);
    assert!(!out.status.success());
    assert!(!default.exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("先用 fs create"));
    assert!(run(&["fs", "create"]).status.success());
    assert!(default.exists());
    assert!(run(&["fs", "info"]).status.success());
    // 已经存在就不再创建。
    assert!(!run(&["fs", "create"]).status.success());
}
