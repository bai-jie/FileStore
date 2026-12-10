//! FileStore 核心库。

pub mod clock;
pub mod data;
pub mod meta;
pub mod storage;

#[cfg(test)]
mod testkit;
