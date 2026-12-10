//! 放置规划：给定策略、存储位置视图和一个 object 已有的副本，算出应该在哪些位置
//! 新增副本、哪些副本多余，以及每条要求的状态。
//!
//! 规划是不改变任何状态的纯函数。把它建模成最小费用最大流求精确解：
//! 先让尽可能多的要求得到满足（与要求的书写顺序无关），再在这些方案里尽量保留已有的
//! 副本，其次选可用空间多的位置。

use std::collections::{BTreeMap, BTreeSet};

use crate::storage::LocationId;

/// 存储位置的标签：键值对，全部由用户设置。
pub type Tags = BTreeMap<String, String>;

/// 按标签筛选存储位置：所有条件都满足才匹配；没有条件时匹配所有位置。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selector(pub Vec<(String, String)>);

impl Selector {
    pub fn any() -> Self {
        Selector(Vec::new())
    }

    pub fn tag(key: &str, value: &str) -> Self {
        Selector(vec![(key.to_string(), value.to_string())])
    }

    pub fn and(mut self, key: &str, value: &str) -> Self {
        self.0.push((key.to_string(), value.to_string()));
        self
    }

    pub fn matches(&self, tags: &Tags) -> bool {
        self.0.iter().all(|(k, v)| tags.get(k) == Some(v))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Count {
    /// 从符合条件的位置里挑 n 个。
    N(usize),
    /// 每个符合条件的位置各一份（带分散条件时，每个取值一份）。
    All,
}

/// 一条持久副本的要求：`n of 选择器`，可带分散条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requirement {
    pub count: Count,
    pub selector: Selector,
    /// 标签 `键` 取值相同的位置至多选一个。
    pub spread: Option<String>,
}

impl Requirement {
    pub fn n_of(n: usize, selector: Selector) -> Self {
        Self {
            count: Count::N(n),
            selector,
            spread: None,
        }
    }

    pub fn all_of(selector: Selector) -> Self {
        Self {
            count: Count::All,
            selector,
            spread: None,
        }
    }

    pub fn spread_over(mut self, key: &str) -> Self {
        self.spread = Some(key.to_string());
        self
    }
}

/// 写入何时回报完成。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteAck {
    /// 预期位置要求的持久副本全部写好。
    All,
    /// 持久副本达到这么多份就回报，其余由调和器补齐。
    AtLeast(usize),
    /// 写缓存要求的副本写好就回报，持久副本之后由调和器补齐。
    /// 此时还没有持久副本，有持久性窗口；需要策略里有写缓存要求，否则按 `All` 处理。
    CacheDone,
}

/// 缓存要求：希望在哪些存储位置各留一份缓存副本，以及有效期（从最后一次被读取起算）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheSpec {
    pub requirement: Requirement,
    pub ttl: std::time::Duration,
}

/// 策略是一个值：预期位置（一组要求）、读缓存、写缓存和写策略。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    pub durable: Vec<Requirement>,
    pub write_ack: WriteAck,
    /// 读到没有缓存副本的 object 时，按它在这些位置建缓存副本。
    pub read_cache: Option<CacheSpec>,
    /// 新写入的 object 先写到这些位置（`write_ack` 为 `CacheDone` 时写完就回报）。
    pub write_cache: Option<CacheSpec>,
}

impl Policy {
    /// 没有命名层时用的固定策略：任意一个存储位置存一份，写完才回报。
    pub fn single_copy_anywhere() -> Self {
        Self {
            durable: vec![Requirement::n_of(1, Selector::any())],
            write_ack: WriteAck::All,
            read_cache: None,
            write_cache: None,
        }
    }
}

/// 用户设置的意图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    Enabled,
    ReadOnly,
    /// 下线：按离线处理，已有副本仍算已满足、暂不可用。
    Offline,
    /// 排空：其上的副本不再算满足要求，会被放置到别处。
    Draining,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    Online,
    Offline,
}

/// 位置视图里的一个存储位置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationInfo {
    pub id: LocationId,
    pub name: String,
    pub tags: Tags,
    pub intent: Intent,
    pub observed: Observed,
    /// 可用空间；`None` 表示未知。
    pub free: Option<u64>,
}

impl LocationInfo {
    pub fn new(id: LocationId, name: &str) -> Self {
        Self {
            id,
            name: name.to_string(),
            tags: Tags::new(),
            intent: Intent::Enabled,
            observed: Observed::Online,
            free: None,
        }
    }

    pub fn tag(mut self, key: &str, value: &str) -> Self {
        self.tags.insert(key.to_string(), value.to_string());
        self
    }

    /// 能接受新写入：意图是启用、在线、还有空间。
    pub fn writable(&self) -> bool {
        self.intent == Intent::Enabled && self.observed == Observed::Online && self.free != Some(0)
    }

    /// 其上的已有副本现在读得到。
    pub fn available(&self) -> bool {
        self.observed == Observed::Online && self.intent != Intent::Offline
    }
}

/// 提供位置视图。由位置管理实现，数据层只读取。
pub trait Locations: Send + Sync {
    fn locations(&self) -> Vec<LocationInfo>;
}

/// 提供策略。由使用数据层的一方实现，数据层不保存策略定义。
pub trait PolicyProvider: Send + Sync {
    fn policy_of(&self, blob: crate::data::BlobId) -> Policy;
}

/// 对所有 blob 返回同一个策略。
pub struct FixedPolicy(pub Policy);

impl PolicyProvider for FixedPolicy {
    fn policy_of(&self, _: crate::data::BlobId) -> Policy {
        self.0.clone()
    }
}

/// 每条要求的规划结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequirementPlan {
    /// 需要几份（`all` 为符合条件的位置数或取值数）。
    pub needed: usize,
    /// 已经分配到的位置数（已有副本加要新增的）。
    pub assigned: usize,
    /// 其中已有副本的位置数。
    pub have: usize,
    /// 已有副本里，所在位置现在读不到的份数。
    pub have_unavailable: usize,
    /// 还缺的份数里，因为符合条件的位置离线或不可写而暂时补不了的份数。
    pub waiting: usize,
    /// 没有任何存储位置符合选择器。
    pub no_match: bool,
    /// 有符合条件的位置缺少分散用的标签键。
    pub spread_key_missing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// 每条要求分到的位置（与策略里的要求同序）。
    pub assigned: Vec<Vec<LocationId>>,
    /// 需要新增副本的位置。
    pub add: Vec<LocationId>,
    /// 已有、但不满足任何要求的副本所在的位置。
    pub surplus: Vec<LocationId>,
    pub requirements: Vec<RequirementPlan>,
}

impl Plan {
    /// 每条要求都分配满了。
    pub fn satisfied(&self) -> bool {
        self.requirements
            .iter()
            .all(|r| r.assigned >= r.needed && !r.no_match)
    }

    /// 已经分配的副本里，现在读不到的份数。
    pub fn unavailable(&self) -> usize {
        self.requirements.iter().map(|r| r.have_unavailable).sum()
    }
}

// ---- 最小费用最大流 ----

struct Edge {
    to: usize,
    cap: i64,
    cost: i64,
}

struct Flow {
    edges: Vec<Edge>,
    graph: Vec<Vec<usize>>,
}

impl Flow {
    fn new(nodes: usize) -> Self {
        Self {
            edges: Vec::new(),
            graph: vec![Vec::new(); nodes],
        }
    }

    /// 返回正向边的编号；反向边是编号加一。
    fn add(&mut self, from: usize, to: usize, cap: i64, cost: i64) -> usize {
        let id = self.edges.len();
        self.edges.push(Edge { to, cap, cost });
        self.edges.push(Edge {
            to: from,
            cap: 0,
            cost: -cost,
        });
        self.graph[from].push(id);
        self.graph[to].push(id + 1);
        id
    }

    fn flow_on(&self, edge: usize) -> i64 {
        self.edges[edge + 1].cap
    }

    /// 反复沿费用最小的增广路推流，直到不能再增广。
    fn run(&mut self, source: usize, sink: usize) {
        let n = self.graph.len();
        loop {
            let mut dist = vec![i64::MAX; n];
            let mut prev: Vec<Option<usize>> = vec![None; n];
            let mut in_queue = vec![false; n];
            let mut queue = std::collections::VecDeque::new();
            dist[source] = 0;
            queue.push_back(source);
            while let Some(u) = queue.pop_front() {
                in_queue[u] = false;
                for &e in &self.graph[u] {
                    let edge = &self.edges[e];
                    if edge.cap > 0 && dist[u] != i64::MAX && dist[u] + edge.cost < dist[edge.to] {
                        dist[edge.to] = dist[u] + edge.cost;
                        prev[edge.to] = Some(e);
                        if !in_queue[edge.to] {
                            in_queue[edge.to] = true;
                            queue.push_back(edge.to);
                        }
                    }
                }
            }
            if dist[sink] == i64::MAX {
                return;
            }
            let mut v = sink;
            while let Some(e) = prev[v] {
                self.edges[e].cap -= 1;
                self.edges[e ^ 1].cap += 1;
                v = self.edges[e ^ 1].to;
            }
        }
    }
}

/// 已有副本优先于一切，其次是可用空间多的位置。
const EXISTING_COST: i64 = 0;
const NEW_COST_BASE: i64 = 1;

/// 规划。`existing` 是该 object 已有副本所在的位置。
pub fn plan(policy: &Policy, locations: &[LocationInfo], existing: &[LocationId]) -> Plan {
    let existing: BTreeSet<LocationId> = existing.iter().copied().collect();
    // 可用空间多的排在前面，空间相同按 id，结果确定。
    let mut rank: Vec<usize> = (0..locations.len()).collect();
    rank.sort_by(|&a, &b| {
        let (la, lb) = (&locations[a], &locations[b]);
        lb.free
            .unwrap_or(u64::MAX)
            .cmp(&la.free.unwrap_or(u64::MAX))
            .then(la.id.cmp(&lb.id))
    });
    let mut rank_of = vec![0usize; locations.len()];
    for (r, &i) in rank.iter().enumerate() {
        rank_of[i] = r;
    }

    let req_count = policy.durable.len();
    let mut result = Plan {
        assigned: vec![Vec::new(); req_count],
        requirements: vec![RequirementPlan::default(); req_count],
        ..Plan::default()
    };

    // 节点编号：0 源，1 汇，之后是 要求、(要求,组)、位置。
    let mut next = 2;
    let source = 0;
    let sink = 1;
    let req_node: Vec<usize> = (0..req_count)
        .map(|_| {
            next += 1;
            next - 1
        })
        .collect();
    let loc_node: Vec<usize> = (0..locations.len())
        .map(|_| {
            next += 1;
            next - 1
        })
        .collect();
    // 每条要求的分组：键是分散取值（没有该键的位置各自一组），值是该组的位置下标。
    let mut group_defs: Vec<Vec<Vec<usize>>> = Vec::new();
    for (ri, req) in policy.durable.iter().enumerate() {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (li, loc) in locations.iter().enumerate() {
            if loc.intent == Intent::Draining || !req.selector.matches(&loc.tags) {
                continue;
            }
            let key = match &req.spread {
                Some(k) => match loc.tags.get(k) {
                    Some(v) => format!("v:{v}"),
                    None => {
                        result.requirements[ri].spread_key_missing = true;
                        format!("u:{li}")
                    }
                },
                None => format!("u:{li}"),
            };
            groups.entry(key).or_default().push(li);
        }
        group_defs.push(groups.into_values().collect());
    }
    let group_node: Vec<Vec<usize>> = group_defs
        .iter()
        .map(|gs| {
            gs.iter()
                .map(|_| {
                    next += 1;
                    next - 1
                })
                .collect()
        })
        .collect();

    let mut flow = Flow::new(next);
    let mut location_edges: Vec<Vec<(usize, usize)>> = vec![Vec::new(); req_count]; // (边编号, 位置下标)
    for (ri, req) in policy.durable.iter().enumerate() {
        let groups = &group_defs[ri];
        let matching: usize = groups.iter().map(Vec::len).sum();
        let needed = match req.count {
            Count::N(n) => n,
            Count::All => groups.len().max(1),
        };
        result.requirements[ri].needed = needed;
        result.requirements[ri].no_match = matching == 0;
        flow.add(source, req_node[ri], needed as i64, 0);
        for (gi, members) in groups.iter().enumerate() {
            flow.add(req_node[ri], group_node[ri][gi], 1, 0);
            for &li in members {
                let loc = &locations[li];
                let has = existing.contains(&loc.id);
                if !has && !loc.writable() {
                    continue;
                }
                let cost = if has {
                    EXISTING_COST
                } else {
                    NEW_COST_BASE + rank_of[li] as i64
                };
                let e = flow.add(group_node[ri][gi], loc_node[li], 1, cost);
                location_edges[ri].push((e, li));
            }
        }
    }
    for &n in &loc_node {
        flow.add(n, sink, 1, 0);
    }
    flow.run(source, sink);

    let mut used: BTreeSet<LocationId> = BTreeSet::new();
    for ri in 0..req_count {
        for &(e, li) in &location_edges[ri] {
            if flow.flow_on(e) > 0 {
                let loc = &locations[li];
                result.assigned[ri].push(loc.id);
                used.insert(loc.id);
                let rp = &mut result.requirements[ri];
                rp.assigned += 1;
                if existing.contains(&loc.id) {
                    rp.have += 1;
                    if !loc.available() {
                        rp.have_unavailable += 1;
                    }
                } else {
                    result.add.push(loc.id);
                }
            }
        }
        let rp = &mut result.requirements[ri];
        // 缺的份数里，符合条件但暂时不能写的位置（离线、只读、没空间）数量。
        let shortfall = rp.needed.saturating_sub(rp.assigned);
        let blocked = group_defs[ri]
            .iter()
            .flatten()
            .filter(|&&li| {
                let loc = &locations[li];
                !used.contains(&loc.id) && !existing.contains(&loc.id) && !loc.writable()
            })
            .count();
        rp.waiting = shortfall.min(blocked);
    }
    result.add.sort();
    result.surplus = existing
        .iter()
        .filter(|id| !used.contains(id))
        .copied()
        .collect();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn lid(n: u8) -> LocationId {
        LocationId([n; 16])
    }

    fn loc(n: u8) -> LocationInfo {
        LocationInfo::new(lid(n), &format!("l{n}"))
    }

    fn policy(reqs: Vec<Requirement>) -> Policy {
        Policy {
            durable: reqs,
            write_ack: WriteAck::All,
            read_cache: None,
            write_cache: None,
        }
    }

    #[test]
    fn picks_the_roomiest_writable_locations() {
        let mut a = loc(1);
        a.free = Some(10);
        let mut b = loc(2);
        b.free = Some(500);
        let mut c = loc(3);
        c.free = Some(100);
        let p = plan(
            &policy(vec![Requirement::n_of(2, Selector::any())]),
            &[a, b, c],
            &[],
        );
        assert_eq!(p.add, vec![lid(2), lid(3)]);
        assert!(p.satisfied());
    }

    #[test]
    fn existing_replicas_are_kept_in_preference_to_roomier_locations() {
        let mut a = loc(1);
        a.free = Some(1);
        let mut b = loc(2);
        b.free = Some(1000);
        let p = plan(
            &policy(vec![Requirement::n_of(1, Selector::any())]),
            &[a, b],
            &[lid(1)],
        );
        assert!(p.add.is_empty());
        assert!(p.surplus.is_empty());
        assert_eq!(p.assigned[0], vec![lid(1)]);
    }

    #[test]
    fn selector_and_shortfall() {
        let ssd = loc(1).tag("media", "ssd");
        let hdd = loc(2).tag("media", "hdd");
        let p = plan(
            &policy(vec![Requirement::n_of(2, Selector::tag("media", "ssd"))]),
            &[ssd, hdd],
            &[],
        );
        // 只有一个符合条件的位置：放一份，标为未达成。
        assert_eq!(p.add, vec![lid(1)]);
        assert!(!p.satisfied());
        assert_eq!(p.requirements[0].needed, 2);
        assert_eq!(p.requirements[0].assigned, 1);
    }

    #[test]
    fn no_matching_location_is_never_satisfied() {
        let p = plan(
            &policy(vec![Requirement::all_of(Selector::tag("media", "tape"))]),
            &[loc(1).tag("media", "ssd")],
            &[],
        );
        assert!(!p.satisfied());
        assert!(p.requirements[0].no_match);
    }

    #[test]
    fn spread_puts_copies_on_different_disks() {
        let locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
        ];
        let p = plan(
            &policy(vec![
                Requirement::n_of(2, Selector::any()).spread_over("disk"),
            ]),
            &locs,
            &[],
        );
        assert!(p.satisfied());
        let disks: BTreeSet<_> = p
            .add
            .iter()
            .map(|id| locs.iter().find(|l| l.id == *id).unwrap().tags["disk"].clone())
            .collect();
        assert_eq!(disks.len(), 2);
    }

    #[test]
    fn all_with_spread_takes_one_per_value() {
        let locs = [
            loc(1).tag("disk", "a"),
            loc(2).tag("disk", "a"),
            loc(3).tag("disk", "b"),
        ];
        let p = plan(
            &policy(vec![
                Requirement::all_of(Selector::any()).spread_over("disk"),
            ]),
            &locs,
            &[lid(2)],
        );
        assert!(p.satisfied());
        assert_eq!(p.requirements[0].needed, 2);
        // 已有的 2 号留着，另一块盘补一份。
        assert_eq!(p.add, vec![lid(3)]);
        assert!(p.surplus.is_empty());
    }

    #[test]
    fn a_missing_spread_key_makes_each_location_its_own_group() {
        let locs = [loc(1), loc(2)];
        let p = plan(
            &policy(vec![
                Requirement::n_of(2, Selector::any()).spread_over("disk"),
            ]),
            &locs,
            &[],
        );
        assert!(p.satisfied());
        assert!(p.requirements[0].spread_key_missing);
    }

    #[test]
    fn offline_replicas_still_count_but_are_reported_unavailable() {
        let mut a = loc(1);
        a.observed = Observed::Offline;
        let b = loc(2);
        let p = plan(
            &policy(vec![Requirement::n_of(1, Selector::any())]),
            &[a, b],
            &[lid(1)],
        );
        assert!(p.satisfied());
        assert!(p.add.is_empty(), "不会因为离线就往别处补副本");
        assert_eq!(p.unavailable(), 1);
    }

    #[test]
    fn draining_replicas_are_replaced_elsewhere_and_become_surplus() {
        let mut a = loc(1);
        a.intent = Intent::Draining;
        let b = loc(2);
        let p = plan(
            &policy(vec![Requirement::n_of(1, Selector::any())]),
            &[a, b],
            &[lid(1)],
        );
        assert_eq!(p.add, vec![lid(2)]);
        assert_eq!(p.surplus, vec![lid(1)]);
    }

    #[test]
    fn read_only_and_full_locations_take_no_new_replicas() {
        let mut a = loc(1);
        a.intent = Intent::ReadOnly;
        let mut b = loc(2);
        b.free = Some(0);
        let c = loc(3);
        let p = plan(
            &policy(vec![Requirement::n_of(1, Selector::any())]),
            &[a, b, c],
            &[],
        );
        assert_eq!(p.add, vec![lid(3)]);
    }

    #[test]
    fn all_waits_for_an_offline_location_instead_of_giving_up() {
        let a = loc(1);
        let mut b = loc(2);
        b.observed = Observed::Offline;
        let p = plan(
            &policy(vec![Requirement::all_of(Selector::any())]),
            &[a, b],
            &[],
        );
        assert_eq!(p.add, vec![lid(1)]);
        assert!(!p.satisfied());
        assert_eq!(p.requirements[0].waiting, 1);
    }

    #[test]
    fn satisfaction_does_not_depend_on_the_order_of_requirements() {
        // 第一条要求如果贪心地拿走唯一的 ssd，第二条就满足不了。
        let locs = [
            loc(1).tag("media", "ssd").tag("disk", "a"),
            loc(2).tag("disk", "a"),
        ];
        let ssd_only = Requirement::n_of(1, Selector::tag("media", "ssd"));
        let any = Requirement::n_of(1, Selector::any());
        let p1 = plan(&policy(vec![any.clone(), ssd_only.clone()]), &locs, &[]);
        let p2 = plan(&policy(vec![ssd_only, any]), &locs, &[]);
        assert!(p1.satisfied() && p2.satisfied());
    }

    // ---- 对着暴力枚举 ----

    fn arb_location(n: u8) -> impl Strategy<Value = LocationInfo> {
        (
            prop::option::of(0u8..2),
            prop::option::of(0u8..2),
            prop::sample::select(vec![
                Intent::Enabled,
                Intent::Enabled,
                Intent::ReadOnly,
                Intent::Offline,
                Intent::Draining,
            ]),
            any::<bool>(),
            prop::option::of(0u64..4),
        )
            .prop_map(move |(media, disk, intent, online, free)| {
                let mut l = loc(n);
                if let Some(m) = media {
                    l = l.tag("media", if m == 0 { "ssd" } else { "hdd" });
                }
                if let Some(d) = disk {
                    l = l.tag("disk", if d == 0 { "a" } else { "b" });
                }
                l.intent = intent;
                l.observed = if online {
                    Observed::Online
                } else {
                    Observed::Offline
                };
                l.free = free;
                l
            })
    }

    fn arb_requirement() -> impl Strategy<Value = Requirement> {
        (
            prop_oneof![(1usize..4).prop_map(Count::N), Just(Count::All)],
            prop::option::of(prop::sample::select(vec!["ssd", "hdd"])),
            any::<bool>(),
        )
            .prop_map(|(count, media, spread)| Requirement {
                count,
                selector: media.map_or(Selector::any(), |m| Selector::tag("media", m)),
                spread: spread.then(|| "disk".to_string()),
            })
    }

    /// 一个分配方案是否合法，以及它的（已分配的份数，费用）。
    fn evaluate(
        reqs: &[Requirement],
        locs: &[LocationInfo],
        existing: &BTreeSet<LocationId>,
        assignment: &[Option<usize>],
    ) -> Option<(usize, i64)> {
        let mut by_req: Vec<Vec<usize>> = vec![Vec::new(); reqs.len()];
        let mut cost = 0i64;
        for (li, a) in assignment.iter().enumerate() {
            let Some(ri) = a else { continue };
            let (l, r) = (&locs[li], &reqs[*ri]);
            let has = existing.contains(&l.id);
            if l.intent == Intent::Draining
                || !r.selector.matches(&l.tags)
                || (!has && !l.writable())
            {
                return None;
            }
            by_req[*ri].push(li);
            cost += if has { 0 } else { 1 };
        }
        let mut total = 0;
        for (ri, r) in reqs.iter().enumerate() {
            let members = &by_req[ri];
            let need = match r.count {
                Count::N(n) => n,
                Count::All => {
                    let groups: BTreeSet<String> = locs
                        .iter()
                        .enumerate()
                        .filter(|(_, l)| {
                            l.intent != Intent::Draining && r.selector.matches(&l.tags)
                        })
                        .map(|(li, l)| match &r.spread {
                            Some(k) => l.tags.get(k).map_or(format!("u{li}"), |v| format!("v{v}")),
                            None => format!("u{li}"),
                        })
                        .collect();
                    groups.len().max(1)
                }
            };
            if members.len() > need {
                return None;
            }
            if let Some(k) = &r.spread {
                let mut seen = BTreeSet::new();
                for &li in members {
                    if let Some(v) = locs[li].tags.get(k)
                        && !seen.insert(v.clone())
                    {
                        return None;
                    }
                }
            }
            total += members.len();
        }
        Some((total, cost))
    }

    proptest! {
        /// 规划结果是合法的，分配的份数最多，并且在份数最多的方案里，新增的副本最少。
        /// （这里的费用只数新增了几份；空间多少的偏好另有测试。）
        #[test]
        fn plan_matches_brute_force(
            locs in (1usize..6).prop_flat_map(|n| {
                (0..n).map(|i| arb_location(i as u8 + 1)).collect::<Vec<_>>()
            }),
            reqs in prop::collection::vec(arb_requirement(), 1..3),
            existing_mask in 0u32..64,
        ) {
            let existing: BTreeSet<LocationId> = locs
                .iter()
                .enumerate()
                .filter(|(i, _)| existing_mask & (1 << i) != 0)
                .map(|(_, l)| l.id)
                .collect();
            let existing_vec: Vec<_> = existing.iter().copied().collect();
            let p = plan(&Policy { durable: reqs.clone(), write_ack: WriteAck::All, read_cache: None, write_cache: None }, &locs, &existing_vec);

            // 规划结果自己的分配必须合法。
            let mut assignment = vec![None; locs.len()];
            for (ri, ids) in p.assigned.iter().enumerate() {
                for id in ids {
                    let li = locs.iter().position(|l| l.id == *id).unwrap();
                    prop_assert!(assignment[li].is_none(), "一个位置被分给了两条要求");
                    assignment[li] = Some(ri);
                }
            }
            let (planned_total, planned_cost) = evaluate(&reqs, &locs, &existing, &assignment)
                .expect("规划出的分配不合法");

            // 暴力枚举所有分配方案，找最优。
            let r = reqs.len();
            let mut best: Option<(usize, i64)> = None;
            let combos = (r + 1).pow(locs.len() as u32);
            for code in 0..combos {
                let mut c = code;
                let mut a = Vec::new();
                for _ in 0..locs.len() {
                    let d = c % (r + 1);
                    c /= r + 1;
                    a.push(if d == 0 { None } else { Some(d - 1) });
                }
                if let Some((total, cost)) = evaluate(&reqs, &locs, &existing, &a) {
                    best = Some(match best {
                        None => (total, cost),
                        Some((bt, bc)) => if total > bt || (total == bt && cost < bc) { (total, cost) } else { (bt, bc) },
                    });
                }
            }
            let (best_total, best_cost) = best.unwrap();
            prop_assert_eq!(planned_total, best_total, "分配的份数不是最多的");
            prop_assert_eq!(planned_cost, best_cost, "新增的副本不是最少的");

            // 与顺序无关：把要求反过来，份数和费用不变。
            let mut reversed = reqs.clone();
            reversed.reverse();
            let q = plan(&Policy { durable: reversed.clone(), write_ack: WriteAck::All, read_cache: None, write_cache: None }, &locs, &existing_vec);
            let mut assignment2 = vec![None; locs.len()];
            for (ri, ids) in q.assigned.iter().enumerate() {
                for id in ids {
                    assignment2[locs.iter().position(|l| l.id == *id).unwrap()] = Some(ri);
                }
            }
            let (t2, c2) = evaluate(&reversed, &locs, &existing, &assignment2).unwrap();
            prop_assert_eq!((t2, c2), (planned_total, planned_cost));
            prop_assert_eq!(p.satisfied(), q.satisfied());
        }
    }
}
