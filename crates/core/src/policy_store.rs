//! 没有命名层时的策略：存在元数据库里的一个全局策略——几份、可选的分散键、写完才回报。

use std::sync::Arc;

use rusqlite::{OptionalExtension, params};

use crate::data::{BlobId, DataError};
use crate::meta::Meta;
use crate::placement::{Policy, PolicyProvider, Requirement, Selector, WriteAck};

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

/// 读取当前策略；没有设置过时是一份、任意位置。
pub fn get(meta: &Meta) -> Result<Policy, DataError> {
    let copies = get_param(meta, "policy.copies")?
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(1);
    let spread = get_param(meta, "policy.spread")?.filter(|s| !s.is_empty());
    let mut req = Requirement::n_of(copies, Selector::any());
    req.spread = spread;
    Ok(Policy {
        durable: vec![req],
        write_ack: WriteAck::All,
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
    }
}
