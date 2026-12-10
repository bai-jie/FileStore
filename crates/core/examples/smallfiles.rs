//! 小文件创建的耗时分布：`cargo run --release -p filestore-core --example smallfiles -- <目录> [个数]`
use std::sync::Arc;
use std::time::Instant;

use filestore_core::clock::SystemClock;
use filestore_core::data::{DataLayer, Options};
use filestore_core::locations;
use filestore_core::meta::Meta;
use filestore_core::naming::{Ctx, Fs, ROOT};
use filestore_core::policy_store::StoredPolicy;
use filestore_core::storage::{Config, builtin_drivers};

fn main() {
    let root = std::path::PathBuf::from(std::env::args().nth(1).unwrap());
    let n: usize = std::env::args()
        .nth(2)
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    std::fs::create_dir_all(root.join("disk")).unwrap();
    let meta = Arc::new(Meta::open(&root.join("m.db")).unwrap());
    meta.init_tile_size(32 << 20).unwrap();
    let path = root.join("disk");
    locations::add(
        &meta,
        &builtin_drivers(),
        &SystemClock,
        "d",
        "local-dir",
        Config::new().with("path", path.to_str().unwrap()),
    )
    .unwrap();
    let a = locations::attach_all(&meta, &builtin_drivers()).unwrap();
    let layer = Arc::new(
        DataLayer::new(
            meta.clone(),
            a.stores,
            Arc::new(SystemClock),
            Options::default(),
        )
        .unwrap()
        .with_policy(Arc::new(StoredPolicy(meta.clone()))),
    );
    let fs = Fs::new(meta, layer, Arc::new(SystemClock)).unwrap();
    let ctx = Ctx::root();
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
    println!(
        "{:.1} ms/文件",
        t.elapsed().as_secs_f64() * 1000.0 / n as f64
    );
}
