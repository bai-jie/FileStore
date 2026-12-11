//! 位置管理（最小版本）：记录存储位置，添加时核对并写入身份标记，启动时接入。
//!
//! 记录里带标签和意图（启用、只读、下线、排空）；观察状态（在线、离线）不持久化，
//! 由启动时的接入结果决定。

use std::fmt;
use std::sync::Arc;

use rusqlite::params;

use crate::clock::Clock;
use crate::data::DataError;
use crate::meta::Meta;
use crate::placement::{Intent, LocationInfo, Observed, Tags};
use crate::storage::managed::{Health, ManagedOptions, ManagedStore};
use crate::storage::{Config, Driver, LocationId, ObjectStore};
use crate::util::{hex, random16};

#[derive(Debug, PartialEq, Eq)]
pub struct ControlError(pub String);

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ControlError {}

impl From<DataError> for ControlError {
    fn from(e: DataError) -> Self {
        ControlError(e.to_string())
    }
}

impl From<rusqlite::Error> for ControlError {
    fn from(e: rusqlite::Error) -> Self {
        ControlError(e.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationRecord {
    pub id: LocationId,
    pub name: String,
    pub driver: String,
    pub config: Config,
    pub tags: Tags,
    pub intent: Intent,
}

fn encode(config: &Config) -> String {
    config.0.iter().map(|(k, v)| format!("{k}={v}\n")).collect()
}

fn decode(s: &str) -> Config {
    let mut c = Config::new();
    for line in s.lines() {
        if let Some((k, v)) = line.split_once('=') {
            c = c.with(k, v);
        }
    }
    c
}

fn find_driver<'a>(
    drivers: &'a [Arc<dyn Driver>],
    name: &str,
) -> Result<&'a Arc<dyn Driver>, ControlError> {
    drivers
        .iter()
        .find(|d| d.info().name == name)
        .ok_or_else(|| ControlError(format!("没有名为 {name} 的驱动")))
}

/// 添加存储位置：检查配置，接入，要求目录里还没有身份标记，写入标记，再记录。
pub fn add(
    meta: &Meta,
    drivers: &[Arc<dyn Driver>],
    clock: &dyn Clock,
    name: &str,
    driver: &str,
    config: Config,
) -> Result<LocationRecord, ControlError> {
    if name.is_empty() {
        return Err(ControlError("名称不能为空".into()));
    }
    if config
        .0
        .iter()
        .any(|(k, v)| k.contains(['=', '\n']) || v.contains('\n'))
    {
        return Err(ControlError("配置项里不能有换行，键里不能有 =".into()));
    }
    let taken: i64 = meta.with(|c| {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM locations WHERE name=?1",
            params![name],
            |r| r.get(0),
        )?)
    })?;
    if taken > 0 {
        return Err(ControlError(format!("名称 {name} 已被使用")));
    }
    let d = find_driver(drivers, driver)?;
    d.check(&config).map_err(ControlError)?;
    let store = d
        .open(&config)
        .map_err(|e| ControlError(format!("无法接入：{e}")))?;
    let result = (|| {
        match store.identity() {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(ControlError(
                    "这个存储位置已有身份标记，已被某个文件系统使用，拒绝添加".into(),
                ));
            }
            Err(e) => return Err(ControlError(format!("无法读取身份标记：{e}"))),
        }
        let id = LocationId(random16());
        store
            .init(id)
            .map_err(|e| ControlError(format!("无法写入身份标记：{e}")))?;
        let now = clock.now().0 as i64;
        meta.with(|c| {
            c.execute(
                "INSERT INTO locations(location_id, name, driver, config, created_at) VALUES(?1, ?2, ?3, ?4, ?5)",
                params![id.0.as_slice(), name, driver, encode(&config), now],
            )?;
            Ok(())
        })?;
        Ok(LocationRecord {
            id,
            name: name.into(),
            driver: driver.into(),
            config,
            tags: Tags::new(),
            intent: Intent::Enabled,
        })
    })();
    // 释放目录上的独占锁，之后由启动时的接入重新持有。
    let _ = store.close();
    result
}

pub fn list(meta: &Meta) -> Result<Vec<LocationRecord>, ControlError> {
    let rows = meta.with(|c| {
        let mut stmt = c.prepare(
            "SELECT location_id, name, driver, config, tags, intent FROM locations ORDER BY created_at, name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    })?;
    rows.into_iter()
        .map(|(id, name, driver, config, tags, intent)| {
            let id: [u8; 16] = id
                .try_into()
                .map_err(|_| ControlError("存储位置 id 长度不对".into()))?;
            Ok(LocationRecord {
                id: LocationId(id),
                name: name.clone(),
                driver,
                config: decode(&config),
                tags: decode_tags(&tags),
                intent: parse_intent(&intent).ok_or_else(|| {
                    ControlError(format!("存储位置 {name} 的意图无法识别：{intent}"))
                })?,
            })
        })
        .collect()
}

fn decode_tags(s: &str) -> Tags {
    s.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

pub fn intent_name(i: Intent) -> &'static str {
    match i {
        Intent::Enabled => "enabled",
        Intent::ReadOnly => "read-only",
        Intent::Offline => "offline",
        Intent::Draining => "draining",
    }
}

pub fn parse_intent(s: &str) -> Option<Intent> {
    Some(match s {
        "enabled" => Intent::Enabled,
        "read-only" => Intent::ReadOnly,
        "offline" => Intent::Offline,
        "draining" => Intent::Draining,
        _ => return None,
    })
}

fn find_by_name(meta: &Meta, name: &str) -> Result<LocationId, ControlError> {
    list(meta)?
        .into_iter()
        .find(|r| r.name == name)
        .map(|r| r.id)
        .ok_or_else(|| ControlError(format!("没有名为 {name} 的存储位置")))
}

/// 整个文件系统里数据的概况。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overview {
    pub objects: u64,
    pub object_bytes: u64,
    /// 持久副本数少于要求的 object 数（不算缓存副本）。
    pub under_replicated: u64,
    /// 没有任何持久副本、只在缓存里的 object 数。
    pub cache_only: u64,
    /// 等待物理删除的文件数。
    pub pending_deletes: u64,
}

/// 数据概况；`copies` 是策略要求的副本数。
pub fn overview(meta: &Meta, copies: usize) -> Result<Overview, ControlError> {
    Ok(meta.with(|c| {
        let one = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Result<i64, crate::data::DataError> {
            Ok(c.query_row(sql, p, |r| r.get(0))?)
        };
        let durable = "(SELECT COUNT(*) FROM replicas r WHERE r.object_id = o.object_id AND r.expire_at IS NULL)";
        Ok(Overview {
            objects: one("SELECT COUNT(*) FROM objects", &[])? as u64,
            object_bytes: one("SELECT COALESCE(SUM(size), 0) FROM objects", &[])? as u64,
            under_replicated: one(
                &format!("SELECT COUNT(*) FROM objects o WHERE {durable} < ?1"),
                &[&(copies as i64)],
            )? as u64,
            cache_only: one(
                &format!("SELECT COUNT(*) FROM objects o WHERE {durable} = 0 AND EXISTS (SELECT 1 FROM replicas r WHERE r.object_id = o.object_id)"),
                &[],
            )? as u64,
            pending_deletes: one("SELECT COUNT(*) FROM gc_queue", &[])? as u64,
        })
    })?)
}

/// 整体替换一个位置的标签。
pub fn set_tags(meta: &Meta, name: &str, tags: &Tags) -> Result<(), ControlError> {
    if tags
        .iter()
        .any(|(k, v)| k.is_empty() || k.contains(['=', '\n']) || v.contains('\n'))
    {
        return Err(ControlError(
            "标签的键不能为空，不能含 = 或换行，值不能含换行".into(),
        ));
    }
    let id = find_by_name(meta, name)?;
    let text: String = tags.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    meta.with(|c| {
        c.execute(
            "UPDATE locations SET tags=?1 WHERE location_id=?2",
            params![text, id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 改名。名字不能和别的存储位置重复。
pub fn rename(meta: &Meta, name: &str, new_name: &str) -> Result<(), ControlError> {
    if new_name.is_empty() {
        return Err(ControlError("名字不能为空".into()));
    }
    let id = find_by_name(meta, name)?;
    if name != new_name && list(meta)?.iter().any(|r| r.name == new_name) {
        return Err(ControlError(format!("已有名为 {new_name} 的存储位置")));
    }
    meta.with(|c| {
        c.execute(
            "UPDATE locations SET name=?1 WHERE location_id=?2",
            params![new_name, id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

pub fn set_intent(meta: &Meta, name: &str, intent: Intent) -> Result<(), ControlError> {
    let id = find_by_name(meta, name)?;
    meta.with(|c| {
        c.execute(
            "UPDATE locations SET intent=?1 WHERE location_id=?2",
            params![intent_name(intent), id.0.as_slice()],
        )?;
        Ok(())
    })?;
    Ok(())
}

/// 一个存储位置上还有多少东西：排空的进度，也是移除前的预览。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Occupancy {
    /// 这里登记的副本数。
    pub replicas: usize,
    /// 其中 object 在别处没有任何副本的数目：移除会丢失这些 object 的数据。
    pub only_copy: usize,
    /// 这些唯一副本占的字节数。
    pub only_copy_bytes: u64,
    /// 这里等待物理删除的文件数（已经不被引用，但还没回收）。
    pub pending_deletes: usize,
}

pub fn occupancy(meta: &Meta, name: &str) -> Result<Occupancy, ControlError> {
    let id = find_by_name(meta, name)?;
    Ok(meta.with(|c| {
        let loc = id.0.as_slice();
        let replicas: i64 = c.query_row(
            "SELECT COUNT(*) FROM replicas WHERE location_id=?1",
            params![loc],
            |r| r.get(0),
        )?;
        let (only, bytes): (i64, i64) = c.query_row(
            "SELECT COUNT(*), COALESCE(SUM(o.stored_size), 0) FROM replicas r
             JOIN objects o ON o.object_id = r.object_id
             WHERE r.location_id=?1
               AND NOT EXISTS (SELECT 1 FROM replicas x WHERE x.object_id = r.object_id AND x.location_id <> ?1)",
            params![loc],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let pending: i64 = c.query_row(
            "SELECT COUNT(*) FROM gc_queue WHERE location_id=?1",
            params![loc],
            |r| r.get(0),
        )?;
        Ok(Occupancy {
            replicas: replicas as usize,
            only_copy: only as usize,
            only_copy_bytes: bytes as u64,
            pending_deletes: pending as usize,
        })
    })?)
}

/// 移除一个存储位置的记录（不动里面的文件）。
///
/// 默认只在它已经空了（没有副本、没有待删除的文件）、并且意图不是启用或只读
/// （还可能有新的写入）时才允许。`force` 时丢掉这里的副本记录和待删除记录：
/// 只在这里有副本的 object 从此读不到，返回丢失的 object 数。
pub fn remove(meta: &Meta, name: &str, force: bool) -> Result<usize, ControlError> {
    let rec = list(meta)?
        .into_iter()
        .find(|r| r.name == name)
        .ok_or_else(|| ControlError(format!("没有名为 {name} 的存储位置")))?;
    let occ = occupancy(meta, name)?;
    if !force {
        if matches!(rec.intent, Intent::Enabled | Intent::ReadOnly) {
            return Err(ControlError(
                "这个存储位置还在使用中：先设为排空（draining）或离线（offline）".into(),
            ));
        }
        if occ.replicas > 0 {
            return Err(ControlError(format!(
                "这里还有 {} 份副本（其中 {} 个 object 只有这一份），先排空",
                occ.replicas, occ.only_copy
            )));
        }
        if occ.pending_deletes > 0 {
            return Err(ControlError(format!(
                "这里还有 {} 个文件等待删除，等回收完成再移除",
                occ.pending_deletes
            )));
        }
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        let loc = rec.id.0.as_slice();
        tx.execute("DELETE FROM replicas WHERE location_id=?1", params![loc])?;
        tx.execute("DELETE FROM gc_queue WHERE location_id=?1", params![loc])?;
        tx.execute("DELETE FROM locations WHERE location_id=?1", params![loc])?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(occ.only_copy)
}

/// 位置视图：记录里的标签和意图，加上这次启动的接入结果（接入成功算在线）。
pub fn view(meta: &Meta, attached: &Attached) -> Result<Vec<LocationInfo>, ControlError> {
    Ok(list(meta)?
        .into_iter()
        .map(|r| {
            let online = attached.stores.iter().any(|(id, _)| *id == r.id);
            LocationInfo {
                id: r.id,
                name: r.name,
                tags: r.tags,
                intent: r.intent,
                observed: if online {
                    Observed::Online
                } else {
                    Observed::Offline
                },
                free: None,
            }
        })
        .collect())
}

/// 运行时的位置视图：记录里的标签和意图（短暂缓存），加上各位置当前的健康状态和空间。
/// 接入失败的位置、离线的位置都是离线。
pub struct LiveLocations {
    meta: Arc<Meta>,
    managed: std::sync::RwLock<Vec<(LocationId, Arc<ManagedStore>)>>,
    cache: std::sync::Mutex<Option<(std::time::Instant, Vec<LocationRecord>)>>,
    ttl: std::time::Duration,
}

impl LiveLocations {
    pub fn new(meta: Arc<Meta>, attached: &Attached) -> Self {
        Self {
            meta,
            managed: std::sync::RwLock::new(attached.managed.clone()),
            cache: std::sync::Mutex::new(None),
            ttl: std::time::Duration::from_secs(1),
        }
    }

    pub fn health_of(&self, id: LocationId) -> Option<Arc<Health>> {
        self.managed
            .read()
            .unwrap()
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, m)| m.health())
    }

    /// 当前接入的所有存储位置的管理句柄。
    pub fn managed(&self) -> Vec<Arc<ManagedStore>> {
        self.managed
            .read()
            .unwrap()
            .iter()
            .map(|(_, m)| m.clone())
            .collect()
    }

    /// 运行中接入一个已经添加（有记录）但还没接入的存储位置。
    pub fn attach_new(
        &self,
        layer: &crate::data::DataLayer,
        drivers: &[Arc<dyn Driver>],
        name: &str,
    ) -> Result<(), String> {
        let rec = list(&self.meta)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|r| r.name == name)
            .ok_or_else(|| format!("没有叫 {name} 的存储位置"))?;
        if self.health_of(rec.id).is_some() {
            return Ok(());
        }
        let store = attach_one(&rec, drivers)?;
        let m = Arc::new(ManagedStore::new(store, ManagedOptions::default()));
        layer.attach(rec.id, m.clone());
        self.managed.write().unwrap().push((rec.id, m));
        self.invalidate();
        Ok(())
    }

    /// 让下次取视图时重新读记录（改了标签或意图之后）。
    /// 不再使用一个存储位置（它的记录已经移除）。
    pub fn detach(&self, layer: &crate::data::DataLayer, id: LocationId) {
        layer.detach(id);
        self.managed.write().unwrap().retain(|(i, _)| *i != id);
        self.invalidate();
    }

    pub fn invalidate(&self) {
        *self.cache.lock().unwrap() = None;
    }

    fn records(&self) -> Vec<LocationRecord> {
        let mut c = self.cache.lock().unwrap();
        if let Some((at, recs)) = c.as_ref()
            && at.elapsed() < self.ttl
        {
            return recs.clone();
        }
        let recs = list(&self.meta).unwrap_or_default();
        *c = Some((std::time::Instant::now(), recs.clone()));
        recs
    }
}

impl crate::placement::Locations for LiveLocations {
    fn locations(&self) -> Vec<LocationInfo> {
        self.records()
            .into_iter()
            .map(|r| {
                let h = self.health_of(r.id);
                let online = h.as_ref().is_some_and(|h| h.online());
                LocationInfo {
                    id: r.id,
                    name: r.name,
                    tags: r.tags,
                    intent: r.intent,
                    observed: if online {
                        Observed::Online
                    } else {
                        Observed::Offline
                    },
                    free: h.and_then(|h| h.space().1),
                }
            })
            .collect()
    }
}

/// 启动时接入的结果。
pub struct Attached {
    /// 数据层用的存储位置（已经包上并发限制和健康状态）。
    pub stores: Vec<(LocationId, Arc<dyn ObjectStore>)>,
    /// 同一批位置的管理句柄，后台探测和位置视图用。
    pub managed: Vec<(LocationId, Arc<ManagedStore>)>,
    /// 没能接入的位置及原因。数据层只会用接入成功的位置。
    pub problems: Vec<(String, String)>,
}

/// 对每个记录的位置尝试接入一次，并核对身份标记。
/// 接入一个存储位置：打开实例并核对身份标记。
fn attach_one(
    rec: &LocationRecord,
    drivers: &[Arc<dyn Driver>],
) -> Result<Arc<dyn ObjectStore>, String> {
    let d = find_driver(drivers, &rec.driver).map_err(|e| e.0)?;
    let store = d.open(&rec.config).map_err(|e| e.to_string())?;
    match store.identity() {
        Ok(Some(id)) if id == rec.id => Ok(Arc::from(store)),
        Ok(Some(other)) => {
            let _ = store.close();
            Err(format!(
                "身份不符：标记是 {}，记录是 {}",
                hex(&other.0),
                hex(&rec.id.0)
            ))
        }
        Ok(None) => {
            let _ = store.close();
            Err("没有身份标记，可能没有挂载".into())
        }
        Err(e) => {
            let _ = store.close();
            Err(e.to_string())
        }
    }
}

pub fn attach_all(meta: &Meta, drivers: &[Arc<dyn Driver>]) -> Result<Attached, ControlError> {
    let mut out = Attached {
        stores: Vec::new(),
        managed: Vec::new(),
        problems: Vec::new(),
    };
    for rec in list(meta)? {
        let attempt = attach_one(&rec, drivers);
        match attempt {
            Ok(store) => {
                let m = Arc::new(ManagedStore::new(store, ManagedOptions::default()));
                out.stores.push((rec.id, m.clone()));
                out.managed.push((rec.id, m));
            }
            Err(reason) => out.problems.push((rec.name, reason)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{ManualClock, Timestamp};
    use crate::storage::builtin_drivers;

    fn setup() -> (Meta, Vec<Arc<dyn Driver>>, ManualClock) {
        (
            Meta::open_memory().unwrap(),
            builtin_drivers(),
            ManualClock::new(Timestamp(5)),
        )
    }

    fn dir_config(p: &std::path::Path) -> Config {
        Config::new().with("path", p.to_str().unwrap())
    }

    #[test]
    fn add_list_and_attach() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ra = add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let rb = add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        assert_ne!(ra.id, rb.id);
        let listed = list(&meta).unwrap();
        assert_eq!(
            listed.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(listed[0].config, dir_config(a.path()));
        let attached = attach_all(&meta, &drivers).unwrap();
        assert_eq!(attached.stores.len(), 2);
        assert!(attached.problems.is_empty());
    }

    #[test]
    fn tags_and_intent_persist_and_feed_the_view() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let ra = add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        let tags: Tags = [("media".to_string(), "ssd".to_string())].into();
        set_tags(&meta, "a", &tags).unwrap();
        set_intent(&meta, "b", Intent::Draining).unwrap();
        assert!(set_tags(&meta, "nope", &tags).is_err());
        let bad: Tags = [("a=b".to_string(), "x".to_string())].into();
        assert!(set_tags(&meta, "a", &bad).is_err());

        let listed = list(&meta).unwrap();
        assert_eq!(listed[0].tags, tags);
        assert_eq!(listed[1].intent, Intent::Draining);

        // 拔掉 a 所在的目录的标记：接入失败，视图里是离线。
        std::fs::remove_file(a.path().join(".location")).unwrap();
        let attached = attach_all(&meta, &drivers).unwrap();
        let view = view(&meta, &attached).unwrap();
        let va = view.iter().find(|l| l.id == ra.id).unwrap();
        assert_eq!(va.observed, Observed::Offline);
        assert_eq!(va.tags, tags);
        let vb = view.iter().find(|l| l.name == "b").unwrap();
        assert_eq!(
            (vb.observed, vb.intent),
            (Observed::Online, Intent::Draining)
        );
    }

    #[test]
    fn a_directory_that_already_carries_a_marker_is_refused() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        let other = Meta::open_memory().unwrap();
        let err = add(
            &other,
            &drivers,
            &clock,
            "again",
            "local-dir",
            dir_config(a.path()),
        );
        assert!(err.unwrap_err().0.contains("身份标记"));
        assert!(list(&other).unwrap().is_empty());
    }

    #[test]
    fn names_are_unique_and_inputs_are_checked() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "x",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        assert!(
            add(
                &meta,
                &drivers,
                &clock,
                "x",
                "local-dir",
                dir_config(b.path())
            )
            .is_err()
        );
        assert!(add(&meta, &drivers, &clock, "y", "nope", dir_config(b.path())).is_err());
        assert!(add(&meta, &drivers, &clock, "y", "local-dir", Config::new()).is_err());
        assert!(
            add(
                &meta,
                &drivers,
                &clock,
                "",
                "local-dir",
                dir_config(b.path())
            )
            .is_err()
        );
        assert_eq!(list(&meta).unwrap().len(), 1);
    }

    #[test]
    fn a_missing_or_swapped_directory_is_reported_not_attached() {
        let (meta, drivers, clock) = setup();
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "a",
            "local-dir",
            dir_config(a.path()),
        )
        .unwrap();
        add(
            &meta,
            &drivers,
            &clock,
            "b",
            "local-dir",
            dir_config(b.path()),
        )
        .unwrap();
        // a 的目录被换成了没有标记的空目录，b 的目录被整个挪走。
        std::fs::remove_file(a.path().join(".location")).unwrap();
        let moved = b.path().with_extension("moved");
        std::fs::rename(b.path(), &moved).unwrap();
        let attached = attach_all(&meta, &drivers).unwrap();
        assert!(attached.stores.is_empty());
        assert_eq!(attached.problems.len(), 2);
        std::fs::rename(&moved, b.path()).unwrap();
    }
}
