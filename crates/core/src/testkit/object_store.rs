//! 存储层的参照模型：一个 `HashMap<id, 字节>`。
//!
//! 随机生成 `Put`、`Get`、`Delete` 序列，同时作用于真实的驱动实例和参照模型，
//! 比较每一步的结果。任何驱动实例都应当通过它，新驱动直接调用
//! [`run_actions`] 即可。

use std::collections::HashMap;

use proptest::prelude::*;

use crate::storage::{ObjectId, ObjectStore, StorageError};

/// 随机操作使用的 id 范围很小，让同一个 id 被反复操作。
const ID_SPACE: u8 = 4;

#[derive(Clone, Debug)]
pub enum Action {
    Put(u8, Vec<u8>),
    Get(u8),
    Delete(u8),
}

fn oid(n: u8) -> ObjectId {
    ObjectId([n; 16])
}

pub fn action_strategy() -> impl Strategy<Value = Action> {
    let id = 0..ID_SPACE;
    prop_oneof![
        3 => (id.clone(), prop::collection::vec(any::<u8>(), 0..32)).prop_map(|(i, d)| Action::Put(i, d)),
        3 => id.clone().prop_map(Action::Get),
        2 => id.prop_map(Action::Delete),
    ]
}

pub fn actions_strategy() -> impl Strategy<Value = Vec<Action>> {
    prop::collection::vec(action_strategy(), 0..60)
}

/// 把操作依次作用于 `store` 和参照模型；第一处不一致时返回说明。
pub fn run_actions(store: &dyn ObjectStore, actions: &[Action]) -> Result<(), String> {
    let mut model: HashMap<u8, Vec<u8>> = HashMap::new();
    for (step, action) in actions.iter().enumerate() {
        let (actual, expected) = match action {
            Action::Put(i, data) => {
                let expected = if model.contains_key(i) {
                    Err(StorageError::AlreadyExists)
                } else {
                    model.insert(*i, data.clone());
                    Ok(Vec::new())
                };
                (store.put(oid(*i), data).map(|()| Vec::new()), expected)
            }
            Action::Get(i) => (
                store.get(oid(*i)),
                model.get(i).cloned().ok_or(StorageError::NotFound),
            ),
            Action::Delete(i) => {
                let expected = model
                    .remove(i)
                    .map(|_| Vec::new())
                    .ok_or(StorageError::NotFound);
                (store.delete(oid(*i)).map(|()| Vec::new()), expected)
            }
        };
        if actual != expected {
            return Err(format!(
                "第 {step} 步 {action:?}：实际 {actual:?}，参照模型 {expected:?}"
            ));
        }
    }
    // 最后核对每个 id 的内容。
    for i in 0..ID_SPACE {
        let actual = store.get(oid(i));
        let expected = model.get(&i).cloned().ok_or(StorageError::NotFound);
        if actual != expected {
            return Err(format!(
                "结束时 id {i}：实际 {actual:?}，参照模型 {expected:?}"
            ));
        }
    }
    Ok(())
}
