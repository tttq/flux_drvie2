//! SQLite 连接池、schema 迁移与通用查询辅助。

use crate::utils::error::{FluxError, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

/// 版本化迁移脚本：新增表结构变更时在数组尾部追加，禁止修改已发布脚本。
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../../migrations/0001_init.sql")),
    (
        "0002_indexes",
        include_str!("../../migrations/0002_indexes.sql"),
    ),
    (
        "0003_storage_mounts",
        include_str!("../../migrations/0003_storage_mounts.sql"),
    ),
    (
        "0004_sessions",
        include_str!("../../migrations/0004_sessions.sql"),
    ),
];

#[derive(Clone)]
pub struct Db {
    pool: SqlitePool,
    path: Option<PathBuf>,
}

impl Db {
    /// 打开（或创建）磁盘数据库。
    pub async fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await.map_err(|err| {
                    FluxError::Config(format!("无法创建数据目录 {}: {err}", parent.display()))
                })?;
            }
        }
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(15))
            .foreign_keys(true)
            .pragma("cache_size", "-20000")
            .pragma("temp_store", "MEMORY");
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .min_connections(1)
            .acquire_timeout(Duration::from_secs(15))
            .connect_with(opts)
            .await?;
        let db = Self {
            pool,
            path: Some(path),
        };
        db.migrate().await?;
        db.harden_file_permissions();
        Ok(db)
    }

    /// 数据库包含云盘凭证与加密主密钥，Unix 下收紧为仅属主可读写。
    fn harden_file_permissions(&self) {
        #[cfg(unix)]
        if let Some(path) = &self.path {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            for suffix in ["-wal", "-shm"] {
                let extra = path.with_file_name(format!(
                    "{}{suffix}",
                    path.file_name()
                        .map(|name| name.to_string_lossy())
                        .unwrap_or_default()
                ));
                let _ = std::fs::set_permissions(extra, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    /// 内存数据库（测试用）。单连接确保所有查询命中同一个库。
    pub async fn open_memory() -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|err| FluxError::Config(format!("内存数据库配置失败: {err}")))?
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await?;
        let db = Self { pool, path: None };
        db.migrate().await?;
        Ok(db)
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 顺序执行未应用的迁移，每个脚本一个事务。
    pub async fn migrate(&self) -> Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS _flux_migrations (
                version TEXT PRIMARY KEY,
                applied_at INTEGER NOT NULL
            )",
        )
        .execute(&self.pool)
        .await?;

        for (version, sql) in MIGRATIONS {
            let applied: Option<String> =
                sqlx::query_scalar("SELECT version FROM _flux_migrations WHERE version = ?")
                    .bind(version)
                    .fetch_optional(&self.pool)
                    .await?;
            if applied.is_some() {
                continue;
            }
            let mut tx = self.pool.begin().await?;
            sqlx::raw_sql(sql).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO _flux_migrations (version, applied_at) VALUES (?, ?)")
                .bind(version)
                .bind(now_ms())
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!(version, "数据库迁移已应用");
        }
        Ok(())
    }

    pub async fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let value = sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(value)
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?, ?)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 数据库内的键值设置（JSON 形式）。
    pub async fn get_json_setting<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
    ) -> Result<Option<T>> {
        match self.get_setting(key).await? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }

    pub async fn set_json_setting<T: serde::Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let raw = serde_json::to_string(value)?;
        self.set_setting(key, &raw).await
    }

    pub async fn table_count(&self, table: &str) -> Result<i64> {
        // 表名来自内部常量，不接受外部输入。
        let sql = format!("SELECT COUNT(*) FROM {table}");
        let count = sqlx::query_scalar::<_, i64>(&sql)
            .fetch_one(&self.pool)
            .await?;
        Ok(count)
    }

    /// 清理过期的审计日志与事件，防止数据库无限膨胀。
    pub async fn prune_history(&self, audit_keep: i64, event_keep: i64) -> Result<()> {
        let cutoff = now_ms() - audit_keep.max(1) * 86_400_000;
        sqlx::query("DELETE FROM audit_log WHERE ts < ?")
            .bind(cutoff)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "DELETE FROM events WHERE seq <= (
                SELECT MAX(seq) - ? FROM events
            )",
        )
        .bind(event_keep.max(100))
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// 毫秒时间戳。
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn ms_to_system(ms: i64) -> std::time::SystemTime {
    use std::time::{Duration, UNIX_EPOCH};
    if ms <= 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    }
}

pub fn system_to_ms(time: std::time::SystemTime) -> i64 {
    use std::time::UNIX_EPOCH;
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 读取一行中的字符串列，缺失时返回默认值。
pub fn col_string(row: &sqlx::sqlite::SqliteRow, name: &str) -> String {
    row.try_get::<String, _>(name).unwrap_or_default()
}

pub fn col_opt_string(row: &sqlx::sqlite::SqliteRow, name: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(name).ok().flatten()
}

pub fn col_i64(row: &sqlx::sqlite::SqliteRow, name: &str) -> i64 {
    row.try_get::<i64, _>(name).unwrap_or_default()
}

pub fn col_u64(row: &sqlx::sqlite::SqliteRow, name: &str) -> u64 {
    row.try_get::<i64, _>(name).unwrap_or(0).max(0) as u64
}

pub fn col_bool(row: &sqlx::sqlite::SqliteRow, name: &str) -> bool {
    row.try_get::<i64, _>(name).unwrap_or(0) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_are_idempotent() {
        let db = Db::open_memory().await.unwrap();
        db.migrate().await.unwrap();
        let count = db.table_count("nodes").await.unwrap();
        assert_eq!(count, 0);
        db.set_setting("k", "v").await.unwrap();
        assert_eq!(db.get_setting("k").await.unwrap().as_deref(), Some("v"));
    }

    #[tokio::test]
    async fn storage_mount_columns_are_migrated() {
        let db = Db::open_memory().await.unwrap();
        db.migrate().await.unwrap();
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('storages')")
                .fetch_all(db.pool())
                .await
                .unwrap();
        for column in [
            "root_path",
            "root_file_id",
            "cache_enabled",
            "encrypt_enabled",
        ] {
            assert!(columns.iter().any(|item| item == column), "缺少列 {column}");
        }
    }

    #[tokio::test]
    async fn clock_roundtrip() {
        let ms = now_ms();
        assert_eq!(system_to_ms(ms_to_system(ms)), ms);
    }
}
