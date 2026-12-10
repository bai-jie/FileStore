use std::fmt;

use crate::storage::{ObjectId, StorageError};

#[derive(Debug, PartialEq, Eq)]
pub enum DataError {
    /// blob 不存在（没创建过，或已删除）。
    BlobNotFound,
    /// 读取需要的 object 没有任何可用副本。
    ObjectUnavailable(ObjectId),
    /// 读到的 object 校验和或大小不对。
    Corrupt(ObjectId),
    /// 提交时发现 object 在待删除表里的登记已失效，这次刷出放弃，缓冲保留，可以重试。
    RegistrationLost,
    /// 没有可写的存储位置，或所有存储位置都写入失败。
    Storage(StorageError),
    /// 元数据库错误，或元数据不符合预期。
    Meta(String),
    /// 没有配置任何存储位置。
    NoLocation,
    /// 内存里还没刷出的数据太多，刷出又没能成功，暂时不再接受写入。
    BufferFull,
}

impl fmt::Display for DataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlobNotFound => write!(f, "blob 不存在"),
            Self::ObjectUnavailable(id) => write!(f, "object {id} 没有可用的副本"),
            Self::Corrupt(id) => write!(f, "object {id} 校验失败"),
            Self::RegistrationLost => write!(f, "待删除表里的登记已失效"),
            Self::Storage(e) => write!(f, "存储层错误：{e}"),
            Self::Meta(m) => write!(f, "元数据库错误：{m}"),
            Self::NoLocation => write!(f, "没有可用的存储位置"),
            Self::BufferFull => write!(f, "未刷出的数据太多，刷出失败，暂不接受写入"),
        }
    }
}

impl std::error::Error for DataError {}

impl From<rusqlite::Error> for DataError {
    fn from(e: rusqlite::Error) -> Self {
        DataError::Meta(e.to_string())
    }
}

impl From<StorageError> for DataError {
    fn from(e: StorageError) -> Self {
        DataError::Storage(e)
    }
}
