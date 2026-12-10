//! FileStore 核心库。

pub mod clock;
pub mod data;
pub mod locations;
pub mod maintenance;
pub mod meta;
pub mod naming;
pub mod placement;
pub mod policy_store;
pub mod storage;
mod util;

#[cfg(test)]
mod testkit;
