//! 元数据多级缓存的一级内存层。
//!
//! 一级：moka 高并发 LRU（本文件）；二级：SQLite `nodes.synced_at` 持久化（inode 层）。
//! TTL 支持运行时调整，便于管理后台改完即生效。

use moka::future::Cache;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct CachedDir {
    pub children: Vec<i64>,
    pub fetched_at: i64,
}

pub struct MetaCache {
    cache: Cache<i64, CachedDir>,
    ttl_secs: AtomicU64,
    enabled: AtomicBool,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl MetaCache {
    pub fn new(capacity: u64, ttl_secs: u64) -> Self {
        let cache = Cache::builder().max_capacity(capacity.max(64)).build();
        Self {
            cache,
            ttl_secs: AtomicU64::new(ttl_secs.max(1)),
            enabled: AtomicBool::new(true),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    pub async fn get(&self, inode: i64) -> Option<CachedDir> {
        if !self.enabled.load(Ordering::Relaxed) {
            return None;
        }
        match self.cache.get(&inode).await {
            Some(entry) => {
                let ttl_ms = self.ttl_secs.load(Ordering::Relaxed) as i64 * 1000;
                if Self::now_ms().saturating_sub(entry.fetched_at) <= ttl_ms {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    Some(entry)
                } else {
                    self.cache.invalidate(&inode).await;
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    pub async fn put(&self, inode: i64, children: Vec<i64>) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        self.cache
            .insert(
                inode,
                CachedDir {
                    children,
                    fetched_at: Self::now_ms(),
                },
            )
            .await;
    }

    pub async fn invalidate(&self, inode: i64) {
        self.cache.invalidate(&inode).await;
    }

    pub async fn clear(&self) {
        self.cache.invalidate_all();
        self.cache.run_pending_tasks().await;
    }

    pub fn set_ttl(&self, ttl_secs: u64) {
        self.ttl_secs.store(ttl_secs.max(1), Ordering::Relaxed);
    }

    pub fn ttl(&self) -> u64 {
        self.ttl_secs.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.cache.entry_count(),
        )
    }
}
