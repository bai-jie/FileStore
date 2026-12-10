use std::fmt;

/// 驱动返回的错误，必须落在这些类别里。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageError {
    /// object 不在这个位置。
    NotFound,
    /// `put` 的 id 已存在。
    AlreadyExists,
    /// 访问不到（盘被拔掉、网络断开）。
    Unavailable,
    /// 可能重试成功的错误。
    Transient(String),
    /// 没有空间写入。
    NoSpace,
    /// 文件系统或设备是只读的。
    ReadOnly,
    /// 需要用户介入，例如无权限、网盘登录过期。
    NeedsAttention(String),
    /// 身份标记与位置记录不一致。
    IdentityMismatch,
    /// 调用了驱动没有声明的能力。
    Unsupported,
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "object 不存在"),
            Self::AlreadyExists => write!(f, "object 已存在"),
            Self::Unavailable => write!(f, "存储位置不可用"),
            Self::Transient(m) => write!(f, "临时错误：{m}"),
            Self::NoSpace => write!(f, "空间不足"),
            Self::ReadOnly => write!(f, "只读"),
            Self::NeedsAttention(m) => write!(f, "需要处理：{m}"),
            Self::IdentityMismatch => write!(f, "身份不符"),
            Self::Unsupported => write!(f, "不支持"),
        }
    }
}

impl std::error::Error for StorageError {}
