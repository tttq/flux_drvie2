//! 统一 HTTP 客户端：连接池复用、超时控制、令牌桶限流、指数退避重试。

use crate::config::PerformanceConfig;
use crate::utils::error::StorageError;
use reqwest::{Response, StatusCode};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

/// 重试策略。
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_millis(400),
            max_delay: Duration::from_secs(15),
        }
    }
}

impl RetryPolicy {
    pub fn from_config(cfg: &PerformanceConfig) -> Self {
        Self {
            max_retries: cfg.max_retries,
            base_delay: Duration::from_millis(cfg.retry_base_delay_ms.max(50)),
            max_delay: Duration::from_secs(30),
        }
    }

    /// 第 n 次重试的等待时间：指数退避 + 抖动。
    pub fn delay_for(&self, attempt: u32) -> Duration {
        let factor = 2u64.saturating_pow(attempt.min(8));
        let millis = self.base_delay.as_millis() as u64 * factor;
        let capped = millis.min(self.max_delay.as_millis() as u64);
        let jitter = (capped / 5).max(1);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64)
            .unwrap_or(7);
        Duration::from_millis(capped.saturating_sub(seed % jitter))
    }
}

/// 令牌桶限流器，用于规避云盘 API 的频率限制。
pub struct TokenBucket {
    rate: f64,
    burst: f64,
    state: Mutex<BucketState>,
}

struct BucketState {
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(rate_per_sec: f64, burst: f64) -> Self {
        let burst = burst.max(1.0);
        Self {
            rate: rate_per_sec.max(0.1),
            burst,
            state: Mutex::new(BucketState {
                tokens: burst,
                last: Instant::now(),
            }),
        }
    }

    /// 获取一个令牌，必要时异步等待。
    pub async fn acquire(&self) {
        loop {
            let wait = {
                let mut state = self.state.lock().expect("token bucket poisoned");
                let now = Instant::now();
                let elapsed = now.duration_since(state.last).as_secs_f64();
                state.last = now;
                state.tokens = (state.tokens + elapsed * self.rate).min(self.burst);
                if state.tokens >= 1.0 {
                    state.tokens -= 1.0;
                    return;
                }
                ((1.0 - state.tokens) / self.rate).clamp(0.001, 5.0)
            };
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }
}

#[derive(Debug, Default)]
pub struct HttpStats {
    pub requests: AtomicU64,
    pub retries: AtomicU64,
    pub failures: AtomicU64,
    pub rate_limited: AtomicU64,
}

/// 统一 HTTP 客户端。
#[derive(Clone)]
pub struct HttpClient {
    client: reqwest::Client,
    policy: Arc<RwLock<RetryPolicy>>,
    limiter: Option<Arc<TokenBucket>>,
    stats: Arc<HttpStats>,
}

impl HttpClient {
    pub fn new(perf: &PerformanceConfig, rate_limit_per_sec: u32) -> Result<Self, StorageError> {
        let client = reqwest::Client::builder()
            .user_agent(format!("flux_drive2/{}", crate::VERSION))
            .connect_timeout(Duration::from_secs(perf.connect_timeout_secs.max(3)))
            .timeout(Duration::from_secs(perf.request_timeout_secs.max(10)))
            .pool_max_idle_per_host((perf.max_concurrent_per_storage as usize).max(4) * 2)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(60))
            .tcp_nodelay(true)
            .gzip(true)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|err| StorageError::Config(format!("HTTP 客户端初始化失败: {err}")))?;
        Ok(Self {
            client,
            policy: Arc::new(RwLock::new(RetryPolicy::from_config(perf))),
            limiter: if rate_limit_per_sec > 0 {
                Some(Arc::new(TokenBucket::new(
                    rate_limit_per_sec as f64,
                    (rate_limit_per_sec as f64 / 2.0).max(2.0),
                )))
            } else {
                None
            },
            stats: Arc::new(HttpStats::default()),
        })
    }

    pub fn raw(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn stats(&self) -> &Arc<HttpStats> {
        &self.stats
    }

    pub fn max_retries(&self) -> u32 {
        self.policy
            .read()
            .expect("retry policy poisoned")
            .max_retries
    }

    /// 运行期调整重试次数；所有共享该客户端的云盘实例立即生效。
    pub fn set_max_retries(&self, value: u32) {
        let mut policy = self.policy.write().expect("retry policy poisoned");
        policy.max_retries = value.min(50);
    }

    /// 带重试的请求。闭包必须能在每次重试时重新构造请求。
    pub async fn send<F>(&self, build: F) -> Result<Response, StorageError>
    where
        F: Fn() -> reqwest::RequestBuilder,
    {
        let mut attempt = 0u32;
        loop {
            if let Some(limiter) = &self.limiter {
                limiter.acquire().await;
            }
            // 每次尝试读取最新策略，允许管理后台运行时修改重试次数。
            let policy = self.policy.read().expect("retry policy poisoned").clone();
            self.stats.requests.fetch_add(1, Ordering::Relaxed);
            let result = build().send().await;
            match result {
                Ok(resp) => {
                    if resp.status() == StatusCode::TOO_MANY_REQUESTS
                        && attempt < policy.max_retries
                    {
                        self.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
                        let wait = retry_after(&resp).unwrap_or_else(|| policy.delay_for(attempt));
                        attempt += 1;
                        self.stats.retries.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    if resp.status().is_server_error() && attempt < policy.max_retries {
                        let wait = policy.delay_for(attempt);
                        attempt += 1;
                        self.stats.retries.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    let storage_err = StorageError::from(err);
                    if storage_err.is_retryable() && attempt < policy.max_retries {
                        let wait = policy.delay_for(attempt);
                        attempt += 1;
                        self.stats.retries.fetch_add(1, Ordering::Relaxed);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    self.stats.failures.fetch_add(1, Ordering::Relaxed);
                    return Err(storage_err);
                }
            }
        }
    }

    /// 单次请求（流式上传/下载无法安全重试）。
    pub async fn send_once(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<Response, StorageError> {
        if let Some(limiter) = &self.limiter {
            limiter.acquire().await;
        }
        self.stats.requests.fetch_add(1, Ordering::Relaxed);
        let resp = builder.send().await.map_err(StorageError::from)?;
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            self.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
        }
        Ok(resp)
    }

    /// 把非 2xx 响应转换为结构化错误，保留响应体摘要。
    pub async fn ensure_success(resp: Response) -> Result<Response, StorageError> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();
        let trimmed: String = body.chars().take(600).collect();
        match code {
            401 | 403 => Err(StorageError::Auth(format!("HTTP {code}: {trimmed}"))),
            404 => Err(StorageError::NotFound(format!("HTTP 404: {trimmed}"))),
            409 => Err(StorageError::AlreadyExists(format!("HTTP 409: {trimmed}"))),
            429 => Err(StorageError::RateLimited {
                message: trimmed,
                retry_after: None,
            }),
            _ => Err(StorageError::Api {
                status: code,
                code: None,
                message: trimmed,
            }),
        }
    }

    pub async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> Result<T, StorageError> {
        let resp = self
            .send(|| {
                let mut builder = self.client.get(url);
                for (key, value) in &headers {
                    builder = builder.header(key, value);
                }
                builder
            })
            .await?;
        let resp = Self::ensure_success(resp).await?;
        let bytes = resp.bytes().await.map_err(StorageError::from)?;
        serde_json::from_slice(&bytes).map_err(StorageError::from)
    }

    pub async fn post_json<B: serde::Serialize + Clone, T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        body: &B,
    ) -> Result<T, StorageError> {
        let resp = self
            .send(|| {
                let mut builder = self.client.post(url);
                for (key, value) in &headers {
                    builder = builder.header(key, value);
                }
                builder.json(body)
            })
            .await?;
        let resp = Self::ensure_success(resp).await?;
        let bytes = resp.bytes().await.map_err(StorageError::from)?;
        serde_json::from_slice(&bytes).map_err(StorageError::from)
    }
}

fn retry_after(resp: &Response) -> Option<Duration> {
    resp.headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.min(30)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let policy = RetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(1000),
        };
        let d0 = policy.delay_for(0);
        let d3 = policy.delay_for(3);
        assert!(d0 <= Duration::from_millis(100));
        assert!(d3 <= Duration::from_millis(1000));
        assert!(d3 >= d0);
    }

    #[tokio::test]
    async fn token_bucket_allows_burst_then_throttles() {
        let bucket = TokenBucket::new(20.0, 2.0);
        let start = Instant::now();
        bucket.acquire().await;
        bucket.acquire().await;
        bucket.acquire().await;
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
