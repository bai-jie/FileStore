//! 存储层：驱动接口、错误分类，以及内存驱动。

mod error;
pub mod local;
pub mod managed;
pub mod memory;
mod types;

pub use error::StorageError;

/// 目录正被另一个实例（运行中的 serve 或 mount）独占时的说明，调用方靠它认出这种情况。
pub const BUSY: &str = "目录已被另一个实例占用";

/// 内置驱动的静态注册表。第一版只有本地目录驱动；内存驱动只用于测试，不在其中。
pub fn builtin_drivers() -> Vec<std::sync::Arc<dyn Driver>> {
    vec![std::sync::Arc::new(local::LocalDirDriver)]
}
pub use types::{Capabilities, Config, DriverInfo, Limits, LocationId, ObjectId, Stat};

/// 驱动（类型）：一种存储实现，无状态。
///
/// 一个驱动可以创建任意多个实例，每个实例对应一个存储位置。
pub trait Driver: Send + Sync {
    fn info(&self) -> DriverInfo;

    /// 检查一份配置是否有效，失败时返回可展示给用户的原因。
    fn check(&self, config: &Config) -> Result<(), String>;

    /// 用配置创建实例。只拿到句柄，不核对身份，身份由调用方通过
    /// [`ObjectStore::identity`] 核对。
    fn open(&self, config: &Config) -> Result<Box<dyn ObjectStore>, StorageError>;
}

/// 实例：一个已配置的存储位置，存取 object。
///
/// 方法都是阻塞的，超时和并发限制由存储管理器负责。
pub trait ObjectStore: Send + Sync {
    /// 只创建，不覆盖。成功返回时 object 已完整、持久、可见；失败不留下残缺的 object。
    /// id 已存在返回 [`StorageError::AlreadyExists`]；同一个 id 的并发调用至多一个成功。
    fn put(&self, id: ObjectId, data: &[u8]) -> Result<(), StorageError>;

    /// 读取整个 object；不存在返回 [`StorageError::NotFound`]。
    fn get(&self, id: ObjectId) -> Result<Vec<u8>, StorageError>;

    /// 删除；不存在返回 [`StorageError::NotFound`]。不要求立即释放空间。
    fn delete(&self, id: ObjectId) -> Result<(), StorageError>;

    /// 总空间和可用空间，按需查询。
    fn stat(&self) -> Result<Stat, StorageError>;

    fn limits(&self) -> Limits;

    fn capabilities(&self) -> Capabilities;

    /// 读出身份标记；没有标记返回 `None`。
    fn identity(&self) -> Result<Option<LocationId>, StorageError>;

    /// 新建位置时写入身份标记。
    fn init(&self, id: LocationId) -> Result<(), StorageError>;

    /// 释放所有资源，用于下线。
    fn close(&self) -> Result<(), StorageError>;
}
