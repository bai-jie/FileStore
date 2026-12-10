//! 基准：本地目录驱动上的吞吐和延迟。用法：
//! `cargo run --release -p filestore-core --example bench -- [目录]`
//! 目录默认在系统临时目录下，要测真实的盘就指向那块盘。

use std::sync::Arc;
use std::time::Instant;

use filestore_core::clock::SystemClock;
use filestore_core::data::{DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::naming::{Ctx, Fs, ROOT};
use filestore_core::placement::Policy;
use filestore_core::policy_store::StoredPolicy;
use filestore_core::storage::{Config, builtin_drivers};

fn setup(
    root: &std::path::Path,
    copies: usize,
    tile: u64,
    opts: Options,
) -> (Arc<Meta>, Arc<DataLayer>) {
    let meta = Arc::new(Meta::open(&root.join(format!("meta-{copies}-{tile}.db"))).unwrap());
    meta.init_tile_size(tile).unwrap();
    for i in 0..copies.max(1) {
        let dir = root.join(format!("disk-{copies}-{tile}-{i}"));
        std::fs::create_dir_all(&dir).unwrap();
        locations::add(
            &meta,
            &builtin_drivers(),
            &SystemClock,
            &format!("d{i}"),
            "local-dir",
            Config::new().with("path", dir.to_str().unwrap()),
        )
        .unwrap();
    }
    filestore_core::policy_store::set(&meta, copies, None).unwrap();
    let attached = locations::attach_all(&meta, &builtin_drivers()).unwrap();
    let layer = DataLayer::new(meta.clone(), attached.stores, Arc::new(SystemClock), opts)
        .unwrap()
        .with_policy(Arc::new(StoredPolicy(meta.clone())));
    let _ = Policy::single_copy_anywhere();
    (meta, Arc::new(layer))
}

fn mib_s(bytes: u64, secs: f64) -> f64 {
    bytes as f64 / 1048576.0 / secs
}

fn main() {
    let base = std::env::args().nth(1);
    let tmp;
    let root = match &base {
        Some(p) => std::path::PathBuf::from(p),
        None => {
            tmp = tempfile_dir();
            tmp.clone()
        }
    };
    std::fs::create_dir_all(&root).unwrap();
    println!("目录：{}", root.display());

    for copies in [1usize, 2] {
        let (meta, layer) = setup(&root, copies, 64 << 20, Options::default());
        let blob = layer.create().unwrap();
        let total: u64 = 256 << 20;
        let chunk = vec![0xA5u8; 1 << 20];
        let t = Instant::now();
        for i in 0..(total >> 20) {
            layer.write_at(blob, i << 20, &chunk).unwrap();
        }
        layer.flush(blob).unwrap();
        let w = t.elapsed().as_secs_f64();
        println!(
            "[{copies} 份] 顺序写 256 MiB（1 MiB 一次，含刷出）：{:.0} MiB/s",
            mib_s(total, w)
        );
        let t = Instant::now();
        for i in 0..(total >> 20) {
            layer.read_at(blob, i << 20, 1 << 20).unwrap();
        }
        println!(
            "[{copies} 份] 顺序读 256 MiB：{:.0} MiB/s",
            mib_s(total, t.elapsed().as_secs_f64())
        );
        // 随机读 4 KiB（每次要取整个 object）。
        let t = Instant::now();
        let n = 200u64;
        let mut x = 12345u64;
        for _ in 0..n {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            layer
                .read_at(blob, (x >> 20) % (total - 4096), 4096)
                .unwrap();
        }
        println!(
            "[{copies} 份] 随机读 4 KiB：{:.2} ms/次",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        // 小写 + 刷出（fsync 路径）。
        let t = Instant::now();
        let n = 100u64;
        for i in 0..n {
            layer.write_at(blob, i * 4096, &[1u8; 100]).unwrap();
            layer.flush(blob).unwrap();
        }
        println!(
            "[{copies} 份] 写 100 字节后刷出：{:.2} ms/次",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        let t = Instant::now();
        let r = layer.compact_blob(blob, true).is_ok();
        println!(
            "[{copies} 份] 整理 100 个小 slice 的 blob（{}）：{:.0} ms",
            if r { "成功" } else { "失败" },
            t.elapsed().as_secs_f64() * 1000.0
        );
        drop(meta);
    }

    // 命名层：小文件和大目录。
    let (meta, layer) = setup(&root, 1, 32 << 20, Options::default());
    let fs = Fs::new(meta, layer, Arc::new(SystemClock)).unwrap();
    let ctx = Ctx::root();
    let n = 2000;
    let t = Instant::now();
    for i in 0..n {
        let a = fs
            .create(&ctx, ROOT, &format!("f{i}"), 0o644, 0o022)
            .unwrap();
        fs.open(&ctx, a.ino, false, true).unwrap();
        fs.write(&ctx, a.ino, 0, &[7u8; 1024]).unwrap();
        fs.flush(a.ino).unwrap();
        fs.close(a.ino).unwrap();
    }
    let s = t.elapsed().as_secs_f64();
    println!(
        "创建并写入 {n} 个 1 KiB 小文件（每个都刷出）：{:.0} 个/s",
        n as f64 / s
    );
    let t = Instant::now();
    let mut count = 0;
    let mut after: Option<String> = None;
    loop {
        let page = fs.readdir(&ctx, ROOT, after.as_deref(), 1000).unwrap();
        if page.is_empty() {
            break;
        }
        count += page.len();
        after = page.last().map(|e| e.name.clone());
    }
    println!(
        "读目录（{count} 项）：{:.1} ms",
        t.elapsed().as_secs_f64() * 1000.0
    );
    let t = Instant::now();
    for i in 0..n {
        fs.lookup(&ctx, ROOT, &format!("f{i}")).unwrap();
    }
    println!(
        "lookup：{:.1} µs/次",
        t.elapsed().as_secs_f64() * 1e6 / n as f64
    );
    let t = Instant::now();
    for i in 0..n {
        fs.rename(
            &ctx,
            ROOT,
            &format!("f{i}"),
            ROOT,
            &format!("g{i}"),
            Default::default(),
        )
        .unwrap();
    }
    println!(
        "rename：{:.1} µs/次",
        t.elapsed().as_secs_f64() * 1e6 / n as f64
    );
}

fn tempfile_dir() -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("filestore-bench-{}", std::process::id()));
    p
}
