//! 位置管理（最小版本）：记录存储位置，添加时核对并写入身份标记，启动时接入。
//!
//! 还没有生命周期状态（启用、只读、下线、排空），所有记录的位置都当作启用。

use std::fmt;
use std::sync::Arc;

use rusqlite::params;

use crate::clock::Clock;
use crate::data::DataError;
use crate::meta::Meta;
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
                    "这个位置已有身份标记，已被某个文件系统使用，拒绝添加".into(),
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
        })
    })();
    // 释放目录上的独占锁，之后由启动时的接入重新持有。
    let _ = store.close();
    result
}

pub fn list(meta: &Meta) -> Result<Vec<LocationRecord>, ControlError> {
    let rows = meta.with(|c| {
        let mut stmt = c.prepare(
            "SELECT location_id, name, driver, config FROM locations ORDER BY created_at, name",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row?);
        }
        Ok(v)
    })?;
    rows.into_iter()
        .map(|(id, name, driver, config)| {
            let id: [u8; 16] = id
                .try_into()
                .map_err(|_| ControlError("位置 id 长度不对".into()))?;
            Ok(LocationRecord {
                id: LocationId(id),
                name,
                driver,
                config: decode(&config),
            })
        })
        .collect()
}

/// 启动时接入的结果。
pub struct Attached {
    pub stores: Vec<(LocationId, Arc<dyn ObjectStore>)>,
    /// 没能接入的位置及原因。数据层只会用接入成功的位置。
    pub problems: Vec<(String, String)>,
}

/// 对每个记录的位置尝试接入一次，并核对身份标记。
pub fn attach_all(meta: &Meta, drivers: &[Arc<dyn Driver>]) -> Result<Attached, ControlError> {
    let mut out = Attached {
        stores: Vec::new(),
        problems: Vec::new(),
    };
    for rec in list(meta)? {
        let attempt = (|| -> Result<Arc<dyn ObjectStore>, String> {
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
        })();
        match attempt {
            Ok(store) => out.stores.push((rec.id, store)),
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
