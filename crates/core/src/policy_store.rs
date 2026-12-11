//! 没有命名层时的策略：存在元数据库里的一个全局策略——几份、可选的分散键、写完才回报。

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::data::{BlobId, DataError};
use crate::meta::Meta;
use crate::placement::{CacheSpec, Policy, PolicyProvider, Requirement, Selector, WriteAck};

pub struct StoredPolicy(pub Arc<Meta>);

fn get_param(meta: &Meta, key: &str) -> Result<Option<String>, DataError> {
    meta.with(|c| {
        Ok(
            c.query_row("SELECT value FROM params WHERE key=?1", params![key], |r| {
                r.get(0)
            })
            .optional()?,
        )
    })
}

/// 当前策略的一行说明，给命令行显示。
pub fn describe(meta: &Meta) -> Result<String, DataError> {
    let p = |key: &str| get_param(meta, key);
    let or_none = |v: Option<String>| v.filter(|s| !s.is_empty()).unwrap_or_else(|| "无".into());
    Ok(format!(
        "副本 {}；分散 {}；读缓存 {}；写缓存 {}；缓存有效期 {} 秒",
        p("policy.copies")?.unwrap_or_else(|| "1".into()),
        or_none(p("policy.spread")?),
        or_none(p("policy.read_cache")?),
        or_none(p("policy.write_cache")?),
        p("policy.cache_ttl")?.unwrap_or_else(|| (7 * 24 * 3600).to_string()),
    ))
}

/// 读取当前策略；没有设置过时是一份、任意位置。
pub fn get(meta: &Meta) -> Result<Policy, DataError> {
    let copies = get_param(meta, "policy.copies")?
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let spread = get_param(meta, "policy.spread")?.filter(|s| !s.is_empty());
    let mut req = Requirement::n_of(copies, Selector::any());
    req.spread = spread;
    let ttl = std::time::Duration::from_secs(
        get_param(meta, "policy.cache_ttl")?
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(7 * 24 * 3600),
    );
    let cache = |key: &str| -> Result<Option<CacheSpec>, DataError> {
        Ok(get_param(meta, key)?
            .and_then(|s| {
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .map(|(k, v)| CacheSpec {
                requirement: Requirement::n_of(1, Selector::tag(&k, &v)),
                ttl,
            }))
    };
    let write_cache = cache("policy.write_cache")?;
    Ok(Policy {
        durable: vec![req],
        write_ack: if write_cache.is_some() {
            WriteAck::CacheDone
        } else {
            WriteAck::All
        },
        read_cache: cache("policy.read_cache")?,
        write_cache,
    })
}

/// 设置缓存：`read` / `write` 是 `标签=值`，选出缓存位置（空串表示不用）；`ttl_secs` 是缓存副本的有效期。
pub fn set_cache(
    meta: &Meta,
    read: Option<&str>,
    write: Option<&str>,
    ttl_secs: Option<u64>,
) -> Result<(), DataError> {
    for v in [read, write].into_iter().flatten() {
        if !v.is_empty() && !v.contains('=') {
            return Err(DataError::Meta("缓存位置要写成 标签=值".into()));
        }
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        for (k, v) in [("policy.read_cache", read), ("policy.write_cache", write)] {
            if let Some(v) = v {
                tx.execute(
                    "INSERT OR REPLACE INTO params(key, value) VALUES(?1, ?2)",
                    params![k, v],
                )?;
            }
        }
        if let Some(t) = ttl_secs {
            tx.execute(
                "INSERT OR REPLACE INTO params(key, value) VALUES('policy.cache_ttl', ?1)",
                params![t.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

pub fn set(meta: &Meta, copies: usize, spread: Option<&str>) -> Result<(), DataError> {
    if copies == 0 {
        return Err(DataError::Meta("份数必须大于零".into()));
    }
    meta.with(|c| {
        let tx = c.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO params(key, value) VALUES('policy.copies', ?1)",
            params![copies.to_string()],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO params(key, value) VALUES('policy.spread', ?1)",
            params![spread.unwrap_or("")],
        )?;
        tx.commit()?;
        Ok(())
    })
}

impl PolicyProvider for StoredPolicy {
    fn policy_of(&self, _: BlobId) -> Policy {
        // 读不出来时退回最保守的一份，不让读写路径因此失败。
        get(&self.0).unwrap_or_else(|_| Policy::single_copy_anywhere())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_round_trip() {
        let meta = Meta::open_memory().unwrap();
        assert_eq!(get(&meta).unwrap(), Policy::single_copy_anywhere());
        set(&meta, 3, Some("disk")).unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.durable[0].count, crate::placement::Count::N(3));
        assert_eq!(p.durable[0].spread.as_deref(), Some("disk"));
        set(&meta, 2, None).unwrap();
        assert_eq!(get(&meta).unwrap().durable[0].spread, None);
        assert!(set(&meta, 0, None).is_err());
        set_cache(&meta, Some("tier=ssd"), Some("tier=ssd"), Some(60)).unwrap();
        let p = get(&meta).unwrap();
        assert_eq!(p.write_ack, WriteAck::CacheDone);
        assert_eq!(p.read_cache.unwrap().ttl.as_secs(), 60);
        set_cache(&meta, Some(""), Some(""), None).unwrap();
        let p = get(&meta).unwrap();
        assert!(p.read_cache.is_none() && p.write_cache.is_none() && p.write_ack == WriteAck::All);
        assert!(set_cache(&meta, Some("bad"), None, None).is_err());
    }
}
