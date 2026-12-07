//! 统一错误类型。
//!
//! 分层约定：
//! - `StorageError` 只描述云盘适配层内部错误，便于各适配器统一返回；
//! - `FluxError` 是系统级错误，能够自动吞并 `StorageError` / `io` / `sqlx` / `reqwest`。

use std::fmt;

/// 云盘适配层统一错误。
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("授权失效: {0}")]
    Auth(String),
    #[error("未找到: {0}")]
    NotFound(String),
    #[error("已存在: {0}")]
    AlreadyExists(String),
    #[error("权限不足: {0}")]
    PermissionDenied(String),
    #[error("触发限流: {message}")]
    RateLimited {
        message: String,
        retry_after: Option<u64>,
    },
    #[error("网络错误: {0}")]
    Network(String),
    #[error("接口错误({status}): {message}")]
    Api {
        status: u16,
        code: Option<String>,
        message: String,
    },
    #[error("不支持的操作: {0}")]
    Unsupported(String),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("配置错误: {0}")]
    Config(String),
    #[error("{0}")]
    Other(String),
}

impl StorageError {
    /// 是否值得重试（临时性网络错误、限流、5xx）。
    pub fn is_retryable(&self) -> bool {
        match self {
            StorageError::RateLimited { .. } | StorageError::Network(_) => true,
            StorageError::Api { status, .. } => *status >= 500 || *status == 429,
            StorageError::Io(err) => matches!(
                err.kind(),
                std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::WouldBlock
            ),
            _ => false,
        }
    }

    pub fn is_auth(&self) -> bool {
        matches!(self, StorageError::Auth(_))
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, StorageError::NotFound(_))
    }

    pub fn api(status: u16, message: impl Into<String>) -> Self {
        StorageError::Api {
            status,
            code: None,
            message: message.into(),
        }
    }
}

impl From<reqwest::Error> for StorageError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            StorageError::Network(format!("请求超时: {err}"))
        } else if err.is_connect() {
            StorageError::Network(format!("连接失败: {err}"))
        } else if err.is_decode() {
            StorageError::Api {
                status: err.status().map(|s| s.as_u16()).unwrap_or(0),
                code: None,
                message: format!("响应解析失败: {err}"),
            }
        } else {
            StorageError::Network(err.to_string())
        }
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(err: serde_json::Error) -> Self {
        StorageError::Other(format!("JSON 解析失败: {err}"))
    }
}

/// 系统级错误。
#[derive(Debug, thiserror::Error)]
pub enum FluxError {
    #[error("未找到: {0}")]
    NotFound(String),
    #[error("已存在: {0}")]
    AlreadyExists(String),
    #[error("参数错误: {0}")]
    Invalid(String),
    #[error("权限不足: {0}")]
    PermissionDenied(String),
    #[error("尚未登录或登录已过期")]
    Unauthorized,
    #[error("操作被拒绝: {0}")]
    Forbidden(String),
    #[error("冲突: {0}")]
    Conflict(String),
    #[error("不支持的操作: {0}")]
    Unsupported(String),
    #[error("存储空间不足")]
    NoSpace,
    #[error("存储错误: {0}")]
    Storage(#[from] StorageError),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("数据库错误: {0}")]
    Db(#[from] sqlx::Error),
    #[error("网络错误: {0}")]
    Http(#[from] reqwest::Error),
    #[error("配置错误: {0}")]
    Config(String),
    #[error("内部错误: {0}")]
    Internal(String),
}

impl FluxError {
    /// HTTP 状态码映射，供管理 API 与 WebDAV 共用。
    pub fn status_code(&self) -> u16 {
        match self {
            FluxError::NotFound(_) => 404,
            FluxError::AlreadyExists(_) | FluxError::Conflict(_) => 409,
            FluxError::Invalid(_) => 400,
            FluxError::PermissionDenied(_) | FluxError::Unauthorized => 401,
            FluxError::Forbidden(_) => 403,
            FluxError::Unsupported(_) => 501,
            FluxError::NoSpace => 507,
            FluxError::Storage(err) => match err {
                StorageError::Auth(_) => 401,
                StorageError::NotFound(_) => 404,
                StorageError::AlreadyExists(_) => 409,
                StorageError::PermissionDenied(_) => 403,
                StorageError::RateLimited { .. } => 429,
                StorageError::Unsupported(_) => 501,
                StorageError::Api { status, .. } if *status >= 400 => *status,
                _ => 502,
            },
            FluxError::Io(_) => 500,
            FluxError::Db(_) => 500,
            FluxError::Http(_) => 502,
            FluxError::Config(_) => 500,
            FluxError::Internal(_) => 500,
        }
    }

    /// 面向 FUSE 的 errno 映射。
    #[cfg(unix)]
    pub fn errno(&self) -> i32 {
        match self {
            FluxError::NotFound(_) | FluxError::Storage(StorageError::NotFound(_)) => libc::ENOENT,
            FluxError::AlreadyExists(_) | FluxError::Storage(StorageError::AlreadyExists(_)) => {
                libc::EEXIST
            }
            FluxError::PermissionDenied(_) | FluxError::Unauthorized => libc::EACCES,
            FluxError::Forbidden(_) | FluxError::Storage(StorageError::PermissionDenied(_)) => {
                libc::EPERM
            }
            FluxError::Unsupported(_) | FluxError::Storage(StorageError::Unsupported(_)) => {
                libc::ENOSYS
            }
            FluxError::NoSpace => libc::ENOSPC,
            FluxError::Invalid(_) => libc::EINVAL,
            FluxError::Conflict(_) => libc::EBUSY,
            _ => libc::EIO,
        }
    }
}

impl From<serde_json::Error> for FluxError {
    fn from(err: serde_json::Error) -> Self {
        FluxError::Internal(format!("JSON 解析失败: {err}"))
    }
}

impl From<toml::de::Error> for FluxError {
    fn from(err: toml::de::Error) -> Self {
        FluxError::Config(format!("配置文件解析失败: {err}"))
    }
}

/// 便捷别名。
pub type Result<T, E = FluxError> = std::result::Result<T, E>;

/// 把错误压平成一行文本，便于写进审计/任务表。
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        out.push_str(" <- ");
        out.push_str(&inner.to_string());
        source = inner.source();
    }
    out
}

impl fmt::Display for ErrorList<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (idx, err) in self.0.iter().enumerate() {
            if idx > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{err}")?;
        }
        Ok(())
    }
}

/// 简单错误列表（批量操作时聚合失败项）。
pub struct ErrorList<'a>(pub Vec<&'a FluxError>);
