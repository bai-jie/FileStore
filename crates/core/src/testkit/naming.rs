//! 命名层的参照模型：一棵内存目录树。随机生成目录树操作，同时作用于真实的命名层和模型，
//! 比较每一步的结果（包括错误）和之后的整棵树。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use proptest::prelude::*;

use crate::clock::{ManualClock, Timestamp};
use crate::data::{DataLayer, Options};
use crate::meta::Meta;
use crate::naming::{Ctx, Fs, FsError, Ino, Kind, ROOT, RenameFlags};
use crate::storage::memory::MemoryStore;
use crate::storage::{LocationId, ObjectStore};

struct World {
    meta: Arc<Meta>,
    store: Arc<MemoryStore>,
    clock: ManualClock,
    fs: Fs,
}

impl World {
    fn new() -> Self {
        let meta = Arc::new(Meta::open_memory().unwrap());
        meta.init_tile_size(16).unwrap();
        let (store, _control) = MemoryStore::standalone(None);
        let store = Arc::new(store);
        let clock = ManualClock::new(Timestamp(1_000_000));
        let fs = Self::open(&meta, &store, &clock);
        World {
            meta,
            store,
            clock,
            fs,
        }
    }

    fn open(meta: &Arc<Meta>, store: &Arc<MemoryStore>, clock: &ManualClock) -> Fs {
        let stores: Vec<(LocationId, Arc<dyn ObjectStore>)> =
            vec![(LocationId([1; 16]), store.clone() as Arc<dyn ObjectStore>)];
        let options = Options {
            max_object_size: 6,
            max_dirty_per_blob: u64::MAX,
            max_dirty_total: u64::MAX,
            ..Options::default()
        };
        let data = Arc::new(
            DataLayer::new(meta.clone(), stores, Arc::new(clock.clone()), options).unwrap(),
        );
        Fs::new(meta.clone(), data, Arc::new(clock.clone())).unwrap()
    }

    /// 丢掉所有内存状态（打开的句柄、没刷出的数据）重新打开。
    fn restart(&mut self) {
        self.fs = Self::open(&self.meta, &self.store, &self.clock);
    }
}

#[derive(Clone, Debug)]
enum MNode {
    File { content: Vec<u8>, durable: Vec<u8> },
    Dir { children: BTreeMap<String, Ino> },
    Symlink(String),
}

/// 模型：inode 编号用真实命名层返回的编号。
#[derive(Default)]
struct Model {
    nodes: HashMap<Ino, MNode>,
    parent: HashMap<Ino, Ino>,
    open: HashMap<Ino, usize>,
}

impl Model {
    fn new() -> Self {
        let mut m = Model::default();
        m.nodes.insert(
            ROOT,
            MNode::Dir {
                children: BTreeMap::new(),
            },
        );
        m.parent.insert(ROOT, ROOT);
        m
    }

    fn children(&self, d: Ino) -> &BTreeMap<String, Ino> {
        match &self.nodes[&d] {
            MNode::Dir { children } => children,
            _ => panic!("not a dir"),
        }
    }

    fn children_mut(&mut self, d: Ino) -> &mut BTreeMap<String, Ino> {
        match self.nodes.get_mut(&d).unwrap() {
            MNode::Dir { children } => children,
            _ => panic!("not a dir"),
        }
    }

    fn is_dir(&self, i: Ino) -> bool {
        matches!(self.nodes.get(&i), Some(MNode::Dir { .. }))
    }

    fn links(&self, i: Ino) -> u32 {
        if self.is_dir(i) {
            2 + self
                .children(i)
                .values()
                .filter(|c| self.is_dir(**c))
                .count() as u32
        } else {
            self.nodes
                .values()
                .filter_map(|n| match n {
                    MNode::Dir { children } => {
                        Some(children.values().filter(|c| **c == i).count() as u32)
                    }
                    _ => None,
                })
                .sum()
        }
    }

    /// 没有名字、也没有句柄的 inode 消失。
    fn collect(&mut self) {
        loop {
            let dead: Vec<Ino> = self
                .nodes
                .keys()
                .copied()
                .filter(|i| *i != ROOT && self.links(*i) == if self.is_dir(*i) { 2 } else { 0 })
                .filter(|i| !self.open.contains_key(i))
                // 目录的“没有名字”要看它是否还挂在某个目录下
                .filter(|i| !self.is_dir(*i) || !self.attached(*i))
                .collect();
            if dead.is_empty() {
                return;
            }
            for i in dead {
                self.nodes.remove(&i);
                self.parent.remove(&i);
            }
        }
    }

    fn attached(&self, i: Ino) -> bool {
        self.nodes
            .values()
            .any(|n| matches!(n, MNode::Dir { children } if children.values().any(|c| *c == i)))
    }

    fn within(&self, mut node: Ino, ancestor: Ino) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            if node == ROOT {
                return false;
            }
            node = self.parent[&node];
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Mkdir {
        dir: usize,
        name: u8,
    },
    Create {
        dir: usize,
        name: u8,
    },
    Symlink {
        dir: usize,
        name: u8,
    },
    Link {
        node: usize,
        dir: usize,
        name: u8,
    },
    Unlink {
        dir: usize,
        name: u8,
    },
    Rmdir {
        dir: usize,
        name: u8,
    },
    Rename {
        sd: usize,
        sn: u8,
        dd: usize,
        dn: u8,
        no_replace: bool,
        exchange: bool,
    },
    Write {
        node: usize,
        off: u64,
        data: Vec<u8>,
    },
    Truncate {
        node: usize,
        len: u64,
    },
    Flush {
        node: usize,
    },
    Open {
        node: usize,
    },
    Close {
        node: usize,
    },
    Restart,
}

fn arb_op() -> impl Strategy<Value = Op> {
    let d = 0usize..6;
    let n = 0u8..4;
    prop_oneof![
        3 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Mkdir { dir, name }),
        4 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Create { dir, name }),
        1 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Symlink { dir, name }),
        2 => (0usize..12, d.clone(), n.clone()).prop_map(|(node, dir, name)| Op::Link { node, dir, name }),
        3 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Unlink { dir, name }),
        2 => (d.clone(), n.clone()).prop_map(|(dir, name)| Op::Rmdir { dir, name }),
        5 => (d.clone(), n.clone(), d.clone(), n.clone(), any::<bool>(), prop::bool::weighted(0.15))
            .prop_map(|(sd, sn, dd, dn, no_replace, exchange)| Op::Rename { sd, sn, dd, dn, no_replace: no_replace && !exchange, exchange }),
        4 => (0usize..12, 0u64..40, prop::collection::vec(any::<u8>(), 1..12))
            .prop_map(|(node, off, data)| Op::Write { node, off, data }),
        1 => (0usize..12, 0u64..50).prop_map(|(node, len)| Op::Truncate { node, len }),
        2 => (0usize..12).prop_map(|node| Op::Flush { node }),
        2 => (0usize..12).prop_map(|node| Op::Open { node }),
        2 => (0usize..12).prop_map(|node| Op::Close { node }),
        1 => Just(Op::Restart),
    ]
}

fn name(n: u8) -> String {
    ["a", "b", "c", "d"][n as usize % 4].to_string()
}

fn sorted(m: &Model, pick: impl Fn(&MNode) -> bool) -> Vec<Ino> {
    let mut v: Vec<Ino> = m
        .nodes
        .iter()
        .filter(|(_, n)| pick(n))
        .map(|(i, _)| *i)
        .collect();
    v.sort();
    v
}

fn run(ops: &[Op]) -> Result<(), String> {
    let mut w = World::new();
    let mut m = Model::new();
    let root = Ctx::root();
    for (step, op) in ops.iter().enumerate() {
        let dirs = sorted(&m, |n| matches!(n, MNode::Dir { .. }));
        let files = sorted(&m, |n| matches!(n, MNode::File { .. }));
        let all = sorted(&m, |_| true);
        let dir = |i: usize| dirs[i % dirs.len()];
        let mismatch = |what: &str, got: String, want: String| {
            Err(format!(
                "第 {step} 步 {op:?} {what}：实际 {got}，模型 {want}"
            ))
        };
        match op {
            Op::Mkdir { dir: d, name: n }
            | Op::Create { dir: d, name: n }
            | Op::Symlink { dir: d, name: n } => {
                let (d, n) = (dir(*d), name(*n));
                let exists = m.children(d).contains_key(&n);
                let r = match op {
                    Op::Mkdir { .. } => w.fs.mkdir(&root, d, &n, 0o755, 0o022),
                    Op::Create { .. } => w.fs.create(&root, d, &n, 0o644, 0o022),
                    _ => w.fs.symlink(&root, d, &n, "target"),
                };
                match (r, exists) {
                    (Ok(_), true) => return mismatch("结果", "成功".into(), "已存在".into()),
                    (Err(FsError::Exists), true) => {}
                    (Err(e), _) => {
                        return mismatch("结果", format!("{e:?}"), format!("exists={exists}"));
                    }
                    (Ok(a), false) => {
                        let node = match op {
                            Op::Mkdir { .. } => {
                                m.parent.insert(a.ino, d);
                                MNode::Dir {
                                    children: BTreeMap::new(),
                                }
                            }
                            Op::Create { .. } => MNode::File {
                                content: vec![],
                                durable: vec![],
                            },
                            _ => MNode::Symlink("target".into()),
                        };
                        m.nodes.insert(a.ino, node);
                        m.children_mut(d).insert(n, a.ino);
                    }
                }
            }
            Op::Link {
                node,
                dir: d,
                name: n,
            } => {
                let (target, d, n) = (all[node % all.len()], dir(*d), name(*n));
                let r = w.fs.link(&root, target, d, &n);
                let want = if m.is_dir(target) {
                    Err(FsError::Perm)
                } else if m.links(target) == 0 {
                    // 只靠打开的句柄活着的孤儿不能复活。
                    Err(FsError::NotFound)
                } else if m.children(d).contains_key(&n) {
                    Err(FsError::Exists)
                } else {
                    Ok(())
                };
                if r.as_ref().err() != want.as_ref().err() {
                    return mismatch("结果", format!("{r:?}"), format!("{want:?}"));
                }
                if r.is_ok() {
                    m.children_mut(d).insert(n, target);
                }
            }
            Op::Unlink { dir: d, name: n } | Op::Rmdir { dir: d, name: n } => {
                let (d, n) = (dir(*d), name(*n));
                let is_unlink = matches!(op, Op::Unlink { .. });
                let r = if is_unlink {
                    w.fs.unlink(&root, d, &n)
                } else {
                    w.fs.rmdir(&root, d, &n)
                };
                let want = match m.children(d).get(&n) {
                    None => Err(FsError::NotFound),
                    Some(c) if is_unlink && m.is_dir(*c) => Err(FsError::IsDir),
                    Some(c) if !is_unlink && !m.is_dir(*c) => Err(FsError::NotDir),
                    Some(c) if !is_unlink && !m.children(*c).is_empty() => Err(FsError::NotEmpty),
                    Some(_) => Ok(()),
                };
                if r != want {
                    return mismatch("结果", format!("{r:?}"), format!("{want:?}"));
                }
                if r.is_ok() {
                    m.children_mut(d).remove(&n);
                }
            }
            Op::Rename {
                sd,
                sn,
                dd,
                dn,
                no_replace,
                exchange,
            } => {
                let (sd, sn, dd, dn) = (dir(*sd), name(*sn), dir(*dd), name(*dn));
                let flags = RenameFlags {
                    no_replace: *no_replace,
                    exchange: *exchange,
                };
                // 覆盖已存在的目标之前，源文件的数据先被刷出（不论之后改名是否成功）。
                if !flags.exchange && !flags.no_replace {
                    let src = m.children(sd).get(&sn).copied();
                    if let (Some(src), true) = (src, m.children(dd).contains_key(&dn))
                        && let Some(MNode::File { content, durable }) = m.nodes.get_mut(&src)
                    {
                        *durable = content.clone();
                    }
                }
                let r = w.fs.rename(&root, sd, &sn, dd, &dn, flags);
                let want = model_rename(&mut m, sd, &sn, dd, &dn, flags);
                if r != want {
                    return mismatch("结果", format!("{r:?}"), format!("{want:?}"));
                }
            }
            Op::Write { node, off, data } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                w.fs.write(&root, f, *off, data)
                    .map_err(|e| format!("第 {step} 步 write {e:?}"))?;
                if let MNode::File { content, .. } = m.nodes.get_mut(&f).unwrap() {
                    let end = *off as usize + data.len();
                    if content.len() < end {
                        content.resize(end, 0);
                    }
                    content[*off as usize..end].copy_from_slice(data);
                }
            }
            Op::Truncate { node, len } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                let set = crate::naming::SetAttr {
                    size: Some(*len),
                    ..Default::default()
                };
                w.fs.setattr(&root, f, &set)
                    .map_err(|e| format!("第 {step} 步 truncate {e:?}"))?;
                if let MNode::File { content, durable } = m.nodes.get_mut(&f).unwrap() {
                    content.resize(*len as usize, 0);
                    // 持久的内容也被截断（或补零），但不包含还没刷出的写入。
                    durable.resize(*len as usize, 0);
                }
            }
            Op::Flush { node } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                w.fs.flush(f)
                    .map_err(|e| format!("第 {step} 步 flush {e:?}"))?;
                if let MNode::File { content, durable } = m.nodes.get_mut(&f).unwrap() {
                    *durable = content.clone();
                }
            }
            Op::Open { node } => {
                if files.is_empty() {
                    continue;
                }
                let f = files[node % files.len()];
                w.fs.open(&root, f, true, true)
                    .map_err(|e| format!("第 {step} 步 open {e:?}"))?;
                *m.open.entry(f).or_default() += 1;
            }
            Op::Close { node } => {
                let opened = sorted_open(&m);
                if opened.is_empty() {
                    continue;
                }
                let f = opened[node % opened.len()];
                w.fs.close(f)
                    .map_err(|e| format!("第 {step} 步 close {e:?}"))?;
                let c = m.open.get_mut(&f).unwrap();
                *c -= 1;
                if *c == 0 {
                    m.open.remove(&f);
                }
                m.collect();
            }
            Op::Restart => {
                w.restart();
                m.open.clear();
                // 没刷出的写入丢失。
                for n in m.nodes.values_mut() {
                    if let MNode::File { content, durable } = n {
                        *content = durable.clone();
                    }
                }
            }
        }
        m.collect();
        compare(&w, &m).map_err(|e| format!("第 {step} 步 {op:?} 之后：{e}"))?;
    }
    Ok(())
}

fn sorted_open(m: &Model) -> Vec<Ino> {
    let mut v: Vec<Ino> = m.open.keys().copied().collect();
    v.sort();
    v
}

fn model_rename(
    m: &mut Model,
    sd: Ino,
    sn: &str,
    dd: Ino,
    dn: &str,
    flags: RenameFlags,
) -> Result<(), FsError> {
    let Some(&src) = m.children(sd).get(sn) else {
        return Err(FsError::NotFound);
    };
    if sd == dd && sn == dn {
        return Ok(());
    }
    let dst = m.children(dd).get(dn).copied();
    if flags.exchange {
        let dst = dst.ok_or(FsError::NotFound)?;
        if m.is_dir(src) && m.within(dd, src) {
            return Err(FsError::Invalid);
        }
        if m.is_dir(dst) && m.within(sd, dst) {
            return Err(FsError::Invalid);
        }
        m.children_mut(sd).insert(sn.to_string(), dst);
        m.children_mut(dd).insert(dn.to_string(), src);
        if m.is_dir(src) {
            m.parent.insert(src, dd);
        }
        if m.is_dir(dst) {
            m.parent.insert(dst, sd);
        }
        return Ok(());
    }
    if m.is_dir(src) && m.within(dd, src) {
        return Err(FsError::Invalid);
    }
    if let Some(d) = dst {
        if flags.no_replace {
            return Err(FsError::Exists);
        }
        if d == src {
            return Ok(());
        }
        match (m.is_dir(src), m.is_dir(d)) {
            (true, false) => return Err(FsError::NotDir),
            (false, true) => return Err(FsError::IsDir),
            (true, true) if !m.children(d).is_empty() => return Err(FsError::NotEmpty),
            _ => {}
        }
        m.children_mut(dd).remove(dn);
    }
    m.children_mut(sd).remove(sn);
    m.children_mut(dd).insert(dn.to_string(), src);
    if m.is_dir(src) {
        m.parent.insert(src, dd);
    }
    Ok(())
}

/// 整棵树必须一致：目录项、类型、链接数、文件内容和长度、符号链接目标；
/// 数据层里的 blob 恰好是还存在的文件的 blob。
fn compare(w: &World, m: &Model) -> Result<(), String> {
    let root = Ctx::root();
    for (ino, node) in &m.nodes {
        let attr =
            w.fs.getattr(*ino)
                .map_err(|e| format!("getattr {ino} {e:?}"))?;
        if attr.nlink != m.links(*ino) {
            return Err(format!(
                "inode {ino} 链接数 {}，模型 {}",
                attr.nlink,
                m.links(*ino)
            ));
        }
        match node {
            MNode::Dir { children } => {
                if attr.kind != Kind::Dir {
                    return Err(format!("inode {ino} 应是目录"));
                }
                let listed =
                    w.fs.readdir(&root, *ino, None, 1000)
                        .map_err(|e| format!("{e:?}"))?;
                let got: Vec<(String, Ino)> =
                    listed.iter().map(|e| (e.name.clone(), e.ino)).collect();
                let want: Vec<(String, Ino)> =
                    children.iter().map(|(k, v)| (k.clone(), *v)).collect();
                if got != want {
                    return Err(format!("目录 {ino} 内容 {got:?}，模型 {want:?}"));
                }
                for (name, child) in children {
                    let a =
                        w.fs.lookup(&root, *ino, name)
                            .map_err(|e| format!("lookup {e:?}"))?;
                    if a.ino != *child {
                        return Err(format!("lookup {name} 得到 {}，模型 {child}", a.ino));
                    }
                }
            }
            MNode::File { content, .. } => {
                if attr.kind != Kind::File || attr.length != content.len() as u64 {
                    return Err(format!(
                        "文件 {ino} 长度 {}，模型 {}",
                        attr.length,
                        content.len()
                    ));
                }
                let got =
                    w.fs.read(*ino, 0, content.len() as u64 + 3)
                        .map_err(|e| format!("{e:?}"))?;
                if &got != content {
                    return Err(format!("文件 {ino} 内容不同"));
                }
            }
            MNode::Symlink(t) => {
                if &w.fs.readlink(*ino).map_err(|e| format!("{e:?}"))? != t {
                    return Err(format!("符号链接 {ino} 目标不同"));
                }
            }
        }
    }
    // 不该存在的 inode 确实没了，blob 数量对得上。
    let inodes: i64 = w
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM inodes", [], |r| r.get(0))?))
        .unwrap();
    if inodes as usize != m.nodes.len() {
        return Err(format!("inode 表有 {inodes} 行，模型 {}", m.nodes.len()));
    }
    let blobs = w.fs.data.list().unwrap().len();
    let files = m
        .nodes
        .values()
        .filter(|n| matches!(n, MNode::File { .. }))
        .count();
    if blobs != files {
        return Err(format!("数据层有 {blobs} 个 blob，模型有 {files} 个文件"));
    }
    Ok(())
}

proptest! {
    #[test]
    fn random_tree_operations_match_the_model(ops in prop::collection::vec(arb_op(), 1..60)) {
        run(&ops).map_err(TestCaseError::fail)?;
    }
}

use crate::naming::{SetAttr, XattrFlag};

fn alice() -> Ctx {
    Ctx::user(1000, 1000)
}

fn bob() -> Ctx {
    Ctx::user(1001, 1001)
}

#[test]
fn permission_bits_gate_lookup_create_and_data_access() {
    let w = World::new();
    let root = Ctx::root();
    let home = w.fs.mkdir(&root, ROOT, "home", 0o755, 0).unwrap();
    w.fs.setattr(
        &root,
        home.ino,
        &SetAttr {
            uid: Some(1000),
            gid: Some(1000),
            ..Default::default()
        },
    )
    .unwrap();
    let f =
        w.fs.create(&alice(), home.ino, "secret", 0o600, 0o077)
            .unwrap();
    assert_eq!((f.uid, f.mode), (1000, 0o600));
    // bob 能进目录看见文件，但不能读写，也不能在目录里创建。
    assert!(w.fs.lookup(&bob(), home.ino, "secret").is_ok());
    assert_eq!(w.fs.open(&bob(), f.ino, true, false), Err(FsError::Access));
    assert_eq!(
        w.fs.create(&bob(), home.ino, "x", 0o644, 0).unwrap_err(),
        FsError::Access
    );
    // 关掉目录的执行位，bob 连查找都不行。
    w.fs.setattr(
        &alice(),
        home.ino,
        &SetAttr {
            mode: Some(0o700),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        w.fs.lookup(&bob(), home.ino, "secret").unwrap_err(),
        FsError::Access
    );
    // 超级用户不受限。
    assert!(w.fs.open(&root, f.ino, true, true).is_ok());
    w.fs.close(f.ino).unwrap();
    // 只有属主能改权限，只有超级用户能改属主。
    assert_eq!(
        w.fs.setattr(
            &bob(),
            f.ino,
            &SetAttr {
                mode: Some(0o777),
                ..Default::default()
            }
        )
        .unwrap_err(),
        FsError::Perm
    );
    assert_eq!(
        w.fs.setattr(
            &alice(),
            f.ino,
            &SetAttr {
                uid: Some(1001),
                ..Default::default()
            }
        )
        .unwrap_err(),
        FsError::Perm
    );
}

#[test]
fn sticky_directories_protect_other_peoples_files() {
    let w = World::new();
    let root = Ctx::root();
    let tmp = w.fs.mkdir(&root, ROOT, "tmp", 0o1777, 0).unwrap();
    assert_eq!(tmp.mode, 0o1777);
    w.fs.create(&alice(), tmp.ino, "a", 0o644, 0).unwrap();
    assert_eq!(w.fs.unlink(&bob(), tmp.ino, "a"), Err(FsError::Perm));
    assert_eq!(
        w.fs.rename(&bob(), tmp.ino, "a", tmp.ino, "b", RenameFlags::default()),
        Err(FsError::Perm)
    );
    w.fs.unlink(&alice(), tmp.ino, "a").unwrap();
}

#[test]
fn setgid_directories_pass_their_group_and_bit_to_new_entries() {
    let w = World::new();
    let root = Ctx::root();
    let d = w.fs.mkdir(&root, ROOT, "shared", 0o777, 0).unwrap();
    w.fs.setattr(
        &root,
        d.ino,
        &SetAttr {
            gid: Some(50),
            mode: Some(0o2777),
            ..Default::default()
        },
    )
    .unwrap();
    let f = w.fs.create(&alice(), d.ino, "f", 0o644, 0).unwrap();
    let sub = w.fs.mkdir(&alice(), d.ino, "sub", 0o755, 0).unwrap();
    assert_eq!(f.gid, 50);
    assert_eq!((sub.gid, sub.mode & 0o2000), (50, 0o2000));
}

#[test]
fn writing_clears_setuid_for_ordinary_users_and_chown_too() {
    let w = World::new();
    let f = w.fs.create(&alice(), ROOT, "bin", 0o4755, 0).unwrap_err();
    assert_eq!(f, FsError::Access); // 根目录只有超级用户可写
    let root = Ctx::root();
    w.fs.setattr(
        &root,
        ROOT,
        &SetAttr {
            mode: Some(0o777),
            ..Default::default()
        },
    )
    .unwrap();
    let f = w.fs.create(&alice(), ROOT, "bin", 0o4755, 0).unwrap();
    assert_eq!(f.mode, 0o4755);
    w.fs.write(&alice(), f.ino, 0, b"x").unwrap();
    assert_eq!(w.fs.getattr(f.ino).unwrap().mode, 0o755);
    w.fs.setattr(
        &alice(),
        f.ino,
        &SetAttr {
            mode: Some(0o6755),
            ..Default::default()
        },
    )
    .unwrap();
    w.fs.write(&root, f.ino, 0, b"y").unwrap();
    assert_eq!(
        w.fs.getattr(f.ino).unwrap().mode,
        0o6755,
        "超级用户写入不清除"
    );
}

#[test]
fn an_unlinked_file_lives_until_the_last_handle_closes() {
    let w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "tmp", 0o644, 0).unwrap();
    w.fs.open(&root, f.ino, true, true).unwrap();
    w.fs.write(&root, f.ino, 0, b"still here").unwrap();
    w.fs.unlink(&root, ROOT, "tmp").unwrap();
    assert_eq!(
        w.fs.lookup(&root, ROOT, "tmp").unwrap_err(),
        FsError::NotFound
    );
    assert_eq!(w.fs.read(f.ino, 0, 20).unwrap(), b"still here");
    assert_eq!(w.fs.getattr(f.ino).unwrap().nlink, 0);
    assert_eq!(w.fs.data.list().unwrap().len(), 1);
    w.fs.close(f.ino).unwrap();
    assert_eq!(w.fs.getattr(f.ino).unwrap_err(), FsError::NotFound);
    assert!(w.fs.data.list().unwrap().is_empty());
}

#[test]
fn orphans_left_by_a_crash_are_collected_at_startup() {
    let mut w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "tmp", 0o644, 0).unwrap();
    w.fs.open(&root, f.ino, true, true).unwrap();
    w.fs.unlink(&root, ROOT, "tmp").unwrap();
    assert_eq!(w.fs.data.list().unwrap().len(), 1);
    w.restart(); // 句柄随进程消失
    assert!(w.fs.data.list().unwrap().is_empty());
    assert_eq!(w.fs.getattr(f.ino).unwrap_err(), FsError::NotFound);
}

#[test]
fn replacing_a_file_by_rename_flushes_the_source_first() {
    let mut w = World::new();
    let root = Ctx::root();
    let new = w.fs.create(&root, ROOT, "new", 0o644, 0).unwrap();
    w.fs.write(&root, new.ino, 0, b"fresh contents").unwrap();
    w.fs.create(&root, ROOT, "target", 0o644, 0).unwrap();
    w.fs.rename(&root, ROOT, "new", ROOT, "target", RenameFlags::default())
        .unwrap();
    w.restart(); // 没有显式刷出就“崩溃”
    let t = w.fs.lookup(&root, ROOT, "target").unwrap();
    assert_eq!(w.fs.read(t.ino, 0, 100).unwrap(), b"fresh contents");
}

#[test]
fn xattrs_follow_their_flags_and_die_with_the_inode() {
    let w = World::new();
    let root = Ctx::root();
    let f = w.fs.create(&root, ROOT, "f", 0o644, 0).unwrap();
    assert_eq!(
        w.fs.get_xattr(&root, f.ino, "user.a").unwrap_err(),
        FsError::NoAttr
    );
    w.fs.set_xattr(&root, f.ino, "user.a", b"1", XattrFlag::Create)
        .unwrap();
    assert_eq!(
        w.fs.set_xattr(&root, f.ino, "user.a", b"2", XattrFlag::Create),
        Err(FsError::Exists)
    );
    assert_eq!(
        w.fs.set_xattr(&root, f.ino, "user.b", b"2", XattrFlag::Replace),
        Err(FsError::NoAttr)
    );
    w.fs.set_xattr(&root, f.ino, "user.a", b"3", XattrFlag::Replace)
        .unwrap();
    w.fs.set_xattr(&root, f.ino, "user.b", b"x", XattrFlag::Any)
        .unwrap();
    assert_eq!(w.fs.get_xattr(&root, f.ino, "user.a").unwrap(), b"3");
    assert_eq!(w.fs.list_xattr(f.ino).unwrap(), vec!["user.a", "user.b"]);
    w.fs.remove_xattr(&root, f.ino, "user.a").unwrap();
    assert_eq!(
        w.fs.remove_xattr(&root, f.ino, "user.a"),
        Err(FsError::NoAttr)
    );
    w.fs.unlink(&root, ROOT, "f").unwrap();
    let left: i64 = w
        .meta
        .with(|c| Ok(c.query_row("SELECT COUNT(*) FROM xattrs", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn names_and_dot_entries_are_validated() {
    let w = World::new();
    let root = Ctx::root();
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert_eq!(
            w.fs.create(&root, ROOT, bad, 0o644, 0).unwrap_err(),
            FsError::Invalid,
            "{bad:?}"
        );
    }
    assert_eq!(
        w.fs.create(&root, ROOT, &"x".repeat(256), 0o644, 0)
            .unwrap_err(),
        FsError::NameTooLong
    );
    assert!(w.fs.create(&root, ROOT, &"x".repeat(255), 0o644, 0).is_ok());
    let d = w.fs.mkdir(&root, ROOT, "d", 0o755, 0).unwrap();
    assert_eq!(w.fs.lookup(&root, d.ino, ".").unwrap().ino, d.ino);
    assert_eq!(w.fs.lookup(&root, d.ino, "..").unwrap().ino, ROOT);
    assert_eq!(w.fs.lookup(&root, ROOT, "..").unwrap().ino, ROOT);
    // 目录不能移进自己的子树。
    let sub = w.fs.mkdir(&root, d.ino, "sub", 0o755, 0).unwrap();
    assert_eq!(
        w.fs.rename(&root, ROOT, "d", sub.ino, "d", RenameFlags::default()),
        Err(FsError::Invalid)
    );
}

#[test]
fn readdir_pages_in_name_order_and_times_move_with_changes() {
    let w = World::new();
    let root = Ctx::root();
    for n in ["c", "a", "b", "d"] {
        w.fs.create(&root, ROOT, n, 0o644, 0).unwrap();
    }
    let first = w.fs.readdir(&root, ROOT, None, 2).unwrap();
    assert_eq!(
        first.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    let rest = w.fs.readdir(&root, ROOT, Some("b"), 10).unwrap();
    assert_eq!(
        rest.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        ["c", "d"]
    );

    let before = w.fs.getattr(ROOT).unwrap();
    w.clock.advance(std::time::Duration::from_secs(5));
    w.fs.create(&root, ROOT, "e", 0o644, 0).unwrap();
    let after = w.fs.getattr(ROOT).unwrap();
    assert!(after.mtime > before.mtime && after.ctime > before.ctime);
    let f = w.fs.lookup(&root, ROOT, "a").unwrap();
    w.clock.advance(std::time::Duration::from_secs(5));
    w.fs.write(&root, f.ino, 0, b"x").unwrap();
    assert!(
        w.fs.getattr(f.ino).unwrap().mtime > f.mtime,
        "写入后立刻可见新的修改时间"
    );
}

#[test]
fn special_files_keep_type_and_device_number_and_follow_link_and_unlink_rules() {
    let w = World::new();
    let root = Ctx::root();
    let a =
        w.fs.mknod(&root, ROOT, "pipe", Kind::Fifo, 0o644, 0o022, 0)
            .unwrap();
    assert_eq!(
        (a.kind, a.mode, a.length, a.nlink),
        (Kind::Fifo, 0o644, 0, 1)
    );
    let d =
        w.fs.mknod(&root, ROOT, "dev", Kind::CharDev, 0o600, 0, 0x0102)
            .unwrap();
    assert_eq!((d.kind, d.rdev), (Kind::CharDev, 0x0102));
    let s =
        w.fs.mknod(&root, ROOT, "sock", Kind::Socket, 0o755, 0, 0)
            .unwrap();
    assert_eq!(s.kind, Kind::Socket);
    // 硬链接和改名都保持类型。
    w.fs.link(&root, a.ino, ROOT, "pipe2").unwrap();
    assert_eq!(w.fs.getattr(a.ino).unwrap().nlink, 2);
    w.fs.unlink(&root, ROOT, "pipe").unwrap();
    assert_eq!(w.fs.lookup(&root, ROOT, "pipe2").unwrap().kind, Kind::Fifo);
    // 普通用户不能创建设备文件，但可以创建管道。
    let u = alice();
    w.fs.setattr(
        &root,
        ROOT,
        &SetAttr {
            mode: Some(0o777),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        w.fs.mknod(&u, ROOT, "d2", Kind::BlockDev, 0o600, 0, 1),
        Err(FsError::Perm)
    );
    w.fs.mknod(&u, ROOT, "p3", Kind::Fifo, 0o600, 0, 0).unwrap();
    // 不能当普通文件打开读写。
    assert!(w.fs.open(&root, d.ino, true, false).is_err());
    // 目录不能用 mknod 创建。
    assert_eq!(
        w.fs.mknod(&root, ROOT, "x", Kind::Dir, 0o755, 0, 0),
        Err(FsError::Invalid)
    );
}
