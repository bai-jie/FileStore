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
