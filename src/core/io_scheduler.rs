//! 读写调度器：分片并发、动态分片、预读、限流、重试与带宽统计。

use crate::config::PerformanceConfig;
use crate::storage::StorageProvider;
use crate::utils::error::StorageError;
use crate::utils::http_client::RetryPolicy;
use bytes::Bytes;
use moka::future::Cache;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Debug, Clone)]
pub struct IoConfig {
    pub default_chunk_size: u64,
    pub min_chunk_size: u64,
    pub max_chunk_size: u64,
    pub max_concurrent: u32,
    pub max_buffer_bytes: u64,
    pub enable_readahead: bool,
    pub readahead_chunks: u32,
    pub stream_buffer: usize,
}

impl IoConfig {
    pub fn from_perf(perf: &PerformanceConfig) -> Self {
        Self {
            default_chunk_size: perf.default_chunk_size,
            min_chunk_size: perf.min_chunk_size,
            max_chunk_size: perf.max_chunk_size,
            max_concurrent: perf.max_concurrent_per_storage.max(1),
            max_buffer_bytes: perf.max_buffer_memory_mb * 1024 * 1024,
            enable_readahead: perf.enable_readahead,
            readahead_chunks: perf.readahead_chunks.max(1),
            stream_buffer: perf.stream_buffer_kb.max(64) * 1024,
        }
    }
}

#[derive(Debug, Default)]
struct Stats {
    read_bytes: AtomicU64,
    write_bytes: AtomicU64,
    read_ops: AtomicU64,
    write_ops: AtomicU64,
    download_bps: AtomicU64,
    upload_bps: AtomicU64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct IoSnapshot {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_ops: u64,
    pub write_ops: u64,
    pub download_bps: u64,
    pub upload_bps: u64,
}

pub struct IoEngine {
    cfg: RwLock<IoConfig>,
    stats: Stats,
    semaphores: Mutex<HashMap<String, Arc<Semaphore>>>,
    chunk_choice: Mutex<HashMap<String, (u64, Instant)>>,
    speeds: Mutex<HashMap<String, f64>>,
    readahead: Cache<String, Bytes>,
    read_state: Mutex<HashMap<String, u64>>,
    buffer_pool: Mutex<Vec<Vec<u8>>>,
    sampler_started: AtomicBool,
    retry_policy: RwLock<RetryPolicy>,
}

impl IoEngine {
    pub fn new(perf: &PerformanceConfig, retry_policy: RetryPolicy) -> Arc<Self> {
        Arc::new(Self {
            cfg: RwLock::new(IoConfig::from_perf(perf)),
            stats: Stats::default(),
            semaphores: Mutex::new(HashMap::new()),
            chunk_choice: Mutex::new(HashMap::new()),
            speeds: Mutex::new(HashMap::new()),
            readahead: Cache::builder()
                .max_capacity(perf.readahead_chunks.max(1) as u64 * 64)
                // 预读缓存必须有短 TTL，避免其他客户端原地修改云端文件后读到旧数据。
                .time_to_live(Duration::from_secs(30))
                .build(),
            read_state: Mutex::new(HashMap::new()),
            buffer_pool: Mutex::new(Vec::new()),
            sampler_started: AtomicBool::new(false),
            retry_policy: RwLock::new(retry_policy),
        })
    }

    pub fn config(&self) -> IoConfig {
        self.cfg.read().expect("io config poisoned").clone()
    }

    pub fn set_config(&self, cfg: IoConfig) {
        *self.cfg.write().expect("io config poisoned") = cfg;
        self.semaphores
            .lock()
            .expect("io semaphores poisoned")
            .clear();
        self.chunk_choice.lock().expect("io chunk poisoned").clear();
    }

    pub fn set_retry_policy(&self, policy: RetryPolicy) {
        *self.retry_policy.write().expect("io retry poisoned") = policy;
    }

    /// 启动每秒一次的带宽采样任务。
    pub fn start_sampler(self: &Arc<Self>) {
        if self.sampler_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            let mut last_read = engine.stats.read_bytes.load(Ordering::Relaxed);
            let mut last_write = engine.stats.write_bytes.load(Ordering::Relaxed);
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let read = engine.stats.read_bytes.load(Ordering::Relaxed);
                let write = engine.stats.write_bytes.load(Ordering::Relaxed);
                engine
                    .stats
                    .download_bps
                    .store(read.saturating_sub(last_read), Ordering::Relaxed);
                engine
                    .stats
                    .upload_bps
                    .store(write.saturating_sub(last_write), Ordering::Relaxed);
                last_read = read;
                last_write = write;
            }
        });
    }

    pub fn snapshot(&self) -> IoSnapshot {
        IoSnapshot {
            read_bytes: self.stats.read_bytes.load(Ordering::Relaxed),
            write_bytes: self.stats.write_bytes.load(Ordering::Relaxed),
            read_ops: self.stats.read_ops.load(Ordering::Relaxed),
            write_ops: self.stats.write_ops.load(Ordering::Relaxed),
            download_bps: self.stats.download_bps.load(Ordering::Relaxed),
            upload_bps: self.stats.upload_bps.load(Ordering::Relaxed),
        }
    }

    pub fn note_write(&self, bytes: u64) {
        self.stats.write_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.stats.write_ops.fetch_add(1, Ordering::Relaxed);
    }

    fn semaphore(&self, mount_id: &str) -> Arc<Semaphore> {
        let mut map = self.semaphores.lock().expect("io semaphores poisoned");
        let max = self
            .cfg
            .read()
            .expect("io config poisoned")
            .max_concurrent
            .max(1) as usize;
        map.entry(mount_id.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(max)))
            .clone()
    }

    /// 根据实测带宽动态决定分片大小（缓存 30 秒）。
    fn chunk_size(&self, mount_id: &str) -> u64 {
        let cfg = self.config();
        {
            let cache = self.chunk_choice.lock().expect("io chunk poisoned");
            if let Some((size, at)) = cache.get(mount_id) {
                if at.elapsed() < Duration::from_secs(30) {
                    return *size;
                }
            }
        }
        let speed = self
            .speeds
            .lock()
            .expect("io speeds poisoned")
            .get(mount_id)
            .copied()
            .unwrap_or(0.0);
        let target = if speed >= 50.0 * 1024.0 * 1024.0 {
            cfg.max_chunk_size
        } else if speed >= 10.0 * 1024.0 * 1024.0 {
            cfg.max_chunk_size.min(8 * 1024 * 1024)
        } else if speed >= 2.0 * 1024.0 * 1024.0 {
            cfg.max_chunk_size.min(4 * 1024 * 1024)
        } else if speed > 0.0 {
            cfg.min_chunk_size
        } else {
            cfg.default_chunk_size
        };
        let size = target.clamp(
            cfg.min_chunk_size.max(64 * 1024),
            cfg.max_chunk_size.max(cfg.min_chunk_size),
        );
        self.chunk_choice
            .lock()
            .expect("io chunk poisoned")
            .insert(mount_id.to_string(), (size, Instant::now()));
        size
    }

    fn note_chunk(&self, mount_id: &str, bytes: u64, elapsed: Duration) {
        if bytes == 0 || elapsed.as_secs_f64() <= 0.0001 {
            return;
        }
        let speed = bytes as f64 / elapsed.as_secs_f64();
        let mut speeds = self.speeds.lock().expect("io speeds poisoned");
        let entry = speeds.entry(mount_id.to_string()).or_insert(speed);
        *entry = *entry * 0.7 + speed * 0.3;
    }

    fn take_buffer(&self, capacity: usize) -> Vec<u8> {
        let mut pool = self.buffer_pool.lock().expect("io pool poisoned");
        while let Some(buf) = pool.pop() {
            if buf.capacity() >= capacity {
                return buf;
            }
        }
        Vec::with_capacity(capacity)
    }

    fn recycle(&self, mut buf: Vec<u8>) {
        buf.clear();
        let mut pool = self.buffer_pool.lock().expect("io pool poisoned");
        if pool.len() < 32 && buf.capacity() <= 32 * 1024 * 1024 {
            pool.push(buf);
        }
    }

    /// 读取指定范围：小请求直读，大请求切分并发，按序拼装。
    pub async fn read_range(
        &self,
        provider: Arc<dyn StorageProvider>,
        mount_id: &str,
        file_id: &str,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        if len == 0 {
            return Ok(Bytes::new());
        }
        let cfg = self.config();
        let chunk = self.chunk_size(mount_id).max(64 * 1024);
        let cache_key = format!("{mount_id}:{file_id}:{offset}:{chunk}");
        if let Some(cached) = self.readahead.get(&cache_key).await {
            if cached.len() >= len as usize {
                // 预读缓存通常按 chunk 存储，调用方可能只请求其中一小段。
                let out = cached.slice(..len as usize);
                self.stats
                    .read_bytes
                    .fetch_add(out.len() as u64, Ordering::Relaxed);
                self.stats.read_ops.fetch_add(1, Ordering::Relaxed);
                return Ok(out);
            }
        }

        let chunks = split_chunks(offset, len, chunk);
        let result = if chunks.len() == 1 {
            let (off, want) = chunks[0];
            self.read_chunk(provider.clone(), mount_id, file_id, off, want)
                .await?
        } else {
            let sem = self.semaphore(mount_id);
            let policy = self.retry_policy.read().expect("io retry poisoned").clone();
            let mut tasks = Vec::with_capacity(chunks.len());
            for (off, want) in chunks {
                let provider = provider.clone();
                let sem = sem.clone();
                let policy = policy.clone();
                tasks.push(async move {
                    let _permit = sem
                        .acquire_owned()
                        .await
                        .map_err(|_| StorageError::Other("并发信号量已关闭".into()))?;
                    read_with_retry(self, &*provider, mount_id, file_id, off, want, &policy).await
                });
            }
            let mut buffer = self.take_buffer(len as usize);
            for item in futures::future::join_all(tasks).await {
                match item {
                    Ok(bytes) => buffer.extend_from_slice(&bytes),
                    Err(err) => {
                        self.recycle(buffer);
                        return Err(err);
                    }
                }
            }
            Bytes::from(buffer)
        };

        // 顺序读判断 + 预读下一片。
        let key = format!("{mount_id}:{file_id}");
        let sequential = {
            let mut state = self.read_state.lock().expect("io read state poisoned");
            let last_end = state.get(&key).copied();
            let sequential = match last_end {
                None => true,
                Some(last) => offset == last,
            };
            state.insert(key, offset + result.len() as u64);
            sequential
        };
        if cfg.enable_readahead && sequential {
            self.prefetch(provider, mount_id, file_id, offset + result.len() as u64)
                .await;
        }

        self.stats
            .read_bytes
            .fetch_add(result.len() as u64, Ordering::Relaxed);
        self.stats.read_ops.fetch_add(1, Ordering::Relaxed);
        Ok(result)
    }

    async fn read_chunk(
        &self,
        provider: Arc<dyn StorageProvider>,
        mount_id: &str,
        file_id: &str,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        let policy = self.retry_policy.read().expect("io retry poisoned").clone();
        read_with_retry(self, &*provider, mount_id, file_id, offset, len, &policy).await
    }

    /// 预读下一片到缓存；失败静默忽略。
    async fn prefetch(
        &self,
        provider: Arc<dyn StorageProvider>,
        mount_id: &str,
        file_id: &str,
        offset: u64,
    ) {
        let cfg = self.config();
        if !cfg.enable_readahead {
            return;
        }
        let chunk = self.chunk_size(mount_id);
        let key = format!("{mount_id}:{file_id}:{offset}:{chunk}");
        if self.readahead.get(&key).await.is_some() {
            return;
        }
        let cache = self.readahead.clone();
        let file_id = file_id.to_string();
        tokio::spawn(async move {
            if let Ok(bytes) = provider.read_range(&file_id, offset, chunk).await {
                if !bytes.is_empty() {
                    cache.insert(key, bytes).await;
                }
            }
        });
    }

    pub fn stream_chunk_size(&self, mount_id: &str) -> u64 {
        self.chunk_size(mount_id)
    }

    pub fn bandwidth_for(&self, mount_id: &str) -> f64 {
        self.speeds
            .lock()
            .expect("io speeds poisoned")
            .get(mount_id)
            .copied()
            .unwrap_or(0.0)
    }
}

/// 拆分读取区间。
pub fn split_chunks(offset: u64, len: u64, chunk: u64) -> Vec<(u64, u64)> {
    let chunk = chunk.max(1);
    let mut out = Vec::new();
    let mut pos = offset;
    let end = offset.saturating_add(len);
    while pos < end {
        let want = (end - pos).min(chunk);
        out.push((pos, want));
        pos += want;
    }
    out
}

async fn read_with_retry(
    engine: &IoEngine,
    provider: &dyn StorageProvider,
    mount_id: &str,
    file_id: &str,
    offset: u64,
    len: u64,
    policy: &RetryPolicy,
) -> Result<Bytes, StorageError> {
    let mut attempt = 0u32;
    loop {
        let started = Instant::now();
        match provider.read_range(file_id, offset, len).await {
            Ok(bytes) => {
                engine.note_chunk(mount_id, bytes.len() as u64, started.elapsed());
                return Ok(bytes);
            }
            Err(err) if err.is_retryable() && attempt < policy.max_retries => {
                let delay = policy.delay_for(attempt);
                attempt += 1;
                tokio::time::sleep(delay).await;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_requests() {
        assert_eq!(split_chunks(0, 10, 4), vec![(0, 4), (4, 4), (8, 2)]);
        assert!(split_chunks(5, 0, 4).is_empty());
    }
}
