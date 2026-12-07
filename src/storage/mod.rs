//! 云盘适配层：统一 Trait、实例管理、各云盘实现。

pub mod aliyundrive;
pub mod baidupan;
pub mod builtin_apps;
pub mod local;
pub mod manager;
pub mod pan115;
pub mod pan115_auth;
pub mod s3;
pub mod tianyi;
pub mod traits;
pub mod webdav_client;

pub use crate::utils::error::StorageError;
pub use manager::{StorageManager, StorageRecord};
pub use traits::{FileMeta, ProviderCapabilities, Quota, StorageProvider, StorageResult};
