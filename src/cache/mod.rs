//! Tiered Cache Abstraction Layer (L1 Memory + L2 External Cache)
//!
//! Separates generic cache drivers from cloud-specific providers:
//! - **L1 Memory**: Moka in-memory cache
//! - **Generic L2 Driver**: `redis-rs` protocol client for Redis
//! - **Cloud L2 Provider**: Upstash TLS (`rediss://`) Redis connection

use crate::error::AppError;
use moka::future::Cache as MokaCache;
use moka::Expiry;
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use serde::{de::DeserializeOwned, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// Upper bound on the L1 cache, counting key and value bytes.
const L1_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Longest wait for Redis at startup.
const REDIS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest wait for one Redis reply. An unresponsive Redis must cost less than recomputing.
const REDIS_REPLY_TIMEOUT: Duration = Duration::from_millis(250);

/// A Redis read as a cache lookup: errors and timeouts are misses.
async fn l2_get(mut redis: ConnectionManager, key: &str) -> Option<String> {
    match tokio::time::timeout(REDIS_REPLY_TIMEOUT, redis.get(key)).await {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => {
            warn!("L2 cache read failed: {err}");
            None
        }
        Err(_) => {
            warn!("L2 cache read timed out");
            None
        }
    }
}

/// Writes in the background: the request that produced the value does not wait for Redis.
fn l2_set(mut redis: ConnectionManager, key: String, value: String, ttl: Duration) {
    tokio::spawn(async move {
        let write = redis.set_ex::<_, _, ()>(key, value, ttl.as_secs());
        if !matches!(
            tokio::time::timeout(REDIS_REPLY_TIMEOUT, write).await,
            Ok(Ok(()))
        ) {
            debug!("L2 cache write failed or timed out");
        }
    });
}

#[derive(Clone)]
struct L1Entry {
    json: String,
    ttl: Duration,
}

/// Expires each L1 entry after its own TTL, counted from its last write.
struct EntryTtl;

impl Expiry<String, L1Entry> for EntryTtl {
    fn expire_after_create(&self, _: &String, entry: &L1Entry, _: Instant) -> Option<Duration> {
        Some(entry.ttl)
    }

    fn expire_after_update(
        &self,
        _: &String,
        entry: &L1Entry,
        _: Instant,
        _: Option<Duration>,
    ) -> Option<Duration> {
        Some(entry.ttl)
    }
}

#[derive(Clone)]
pub struct TieredCache {
    l1_cache: MokaCache<String, L1Entry>,
    l2_redis: Option<ConnectionManager>,
    default_ttl: Duration,
}

impl TieredCache {
    pub async fn new(redis_url: Option<&str>, default_ttl: Duration) -> Self {
        let l1_cache = MokaCache::builder()
            .max_capacity(L1_MAX_BYTES)
            .weigher(|key: &String, entry: &L1Entry| {
                u32::try_from(key.len() + entry.json.len()).unwrap_or(u32::MAX)
            })
            .expire_after(EntryTtl)
            .build();

        let effective_redis_url = redis_url
            .map(String::from)
            .or_else(|| std::env::var("REDIS_URL").ok());

        let l2_redis = if let Some(ref url) = effective_redis_url {
            if !url.trim().is_empty() {
                match redis::Client::open(url.as_str()) {
                    Ok(client) => match tokio::time::timeout(
                        REDIS_CONNECT_TIMEOUT,
                        ConnectionManager::new(client),
                    )
                    .await
                    {
                        Ok(Ok(manager)) => {
                            tracing::info!(
                                "Connected to L2 Redis Cache at {}",
                                crate::config::redact_url(url)
                            );
                            Some(manager)
                        }
                        Ok(Err(err)) => {
                            warn!("Failed to create Redis connection manager: {:?}", err);
                            None
                        }
                        Err(_) => {
                            warn!("Redis did not answer; the cache is per process");
                            None
                        }
                    },
                    Err(err) => {
                        warn!("Failed to open Redis client: {:?}", err);
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        TieredCache {
            l1_cache,
            l2_redis,
            default_ttl,
        }
    }

    /// [`Self::get_or_compute`] for callers whose errors are plain strings.
    pub async fn get_or_insert_with<T, F, Fut>(&self, key: &str, fetch_fn: F) -> Result<T, String>
    where
        T: Serialize + DeserializeOwned + Clone,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, String>>,
    {
        self.coalesce(key, fetch_fn, |e| e).await
    }

    /// Fetches a value from L1 (Memory) or L2 (Redis), computing it on a miss.
    /// The computation's error reaches the caller with its type intact.
    ///
    /// Implements the **L1/L2 Coalescing Funnel**:
    /// Concurrent requests for the same key are coalesced in memory by Moka (`try_get_with`).
    /// Exactly one request checks L2 Redis; if Redis misses, only that single request executes the fallback function.
    /// A cached value that no longer decodes as `T` counts as a miss and is overwritten.
    pub async fn get_or_compute<T, F, Fut>(&self, key: &str, compute: F) -> Result<T, AppError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, AppError>>,
    {
        self.coalesce(key, compute, AppError::InternalServerError)
            .await
    }

    async fn coalesce<T, E, F, Fut>(
        &self,
        key: &str,
        fetch_fn: F,
        codec_error: fn(String) -> E,
    ) -> Result<T, E>
    where
        T: Serialize + DeserializeOwned,
        E: Clone + Send + Sync + 'static,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        if let Some(entry) = self.l1_cache.get(key).await {
            match serde_json::from_str::<T>(&entry.json) {
                Ok(value) => return Ok(value),
                Err(err) => {
                    warn!("Discarding undecodable L1 value for key {}: {}", key, err);
                    self.l1_cache.invalidate(key).await;
                }
            }
        }

        let l2_redis = self.l2_redis.clone();
        let default_ttl = self.default_ttl;
        let key_str = key.to_string();

        let entry = self
            .l1_cache
            .try_get_with(key_str.clone(), async move {
                // 1. Check L2 Redis Cache (Single coalesced request executes network IO to Redis)
                if let Some(redis_conn) = l2_redis.clone() {
                    if let Some(json) = l2_get(redis_conn, &key_str).await {
                        match serde_json::from_str::<T>(&json) {
                            Ok(_) => {
                                debug!("L2 Redis Cache HIT (coalesced) for key: {}", key_str);
                                return Ok(L1Entry {
                                    json,
                                    ttl: default_ttl,
                                });
                            }
                            Err(err) => {
                                warn!("Ignoring undecodable L2 value for key {}: {}", key_str, err)
                            }
                        }
                    }
                }

                // 2. L2 Cache MISS -> Execute DB query or Rayon computation fallback
                debug!(
                    "Cache MISS (coalesced). Fetching from source for key: {}",
                    key_str
                );
                let val = fetch_fn().await?;
                let json = serde_json::to_string(&val).map_err(|e| codec_error(e.to_string()))?;

                // 3. Populate L2 Redis Cache asynchronously (fire-and-forget)
                if let Some(redis_conn) = l2_redis {
                    l2_set(redis_conn, key_str.clone(), json.clone(), default_ttl);
                }

                Ok(L1Entry {
                    json,
                    ttl: default_ttl,
                })
            })
            .await
            .map_err(|e: Arc<E>| e.as_ref().clone())?;

        serde_json::from_str::<T>(&entry.json).map_err(|e| codec_error(e.to_string()))
    }

    async fn insert_l1(&self, key: &str, json: String, ttl: Duration) {
        self.l1_cache
            .insert(key.to_string(), L1Entry { json, ttl })
            .await;
    }

    /// Invalidates a key across both L1 and L2 caches
    pub async fn invalidate(&self, key: &str) {
        self.l1_cache.invalidate(key).await;

        if let Some(mut redis_conn) = self.l2_redis.clone() {
            let key_str = key.to_string();
            tokio::spawn(async move {
                let _: Result<(), redis::RedisError> = redis_conn.del(key_str).await;
            });
        }
    }

    /// Fetches a raw String directly from L1 (Memory) or L2 (Redis) without serialization
    pub async fn get_raw(&self, key: &str) -> Option<String> {
        if let Some(entry) = self.l1_cache.get(key).await {
            return Some(entry.json);
        }
        if let Some(redis_conn) = self.l2_redis.clone() {
            if let Some(val) = l2_get(redis_conn, key).await {
                self.insert_l1(key, val.clone(), self.default_ttl).await;
                return Some(val);
            }
        }
        None
    }

    /// Sets a raw String in L1 (Memory) and L2 (Redis) with custom TTL
    pub async fn set_raw(&self, key: &str, value: String, ttl: Duration) {
        self.insert_l1(key, value.clone(), ttl).await;
        if let Some(redis_conn) = self.l2_redis.clone() {
            l2_set(redis_conn, key.to_string(), value, ttl);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn l1_is_bounded_by_bytes_not_entries() {
        let cache = TieredCache::new(None, Duration::from_secs(60)).await;
        let mib = "x".repeat(1024 * 1024);
        for i in 0..200 {
            cache
                .set_raw(&format!("k{i}"), mib.clone(), Duration::from_secs(60))
                .await;
        }
        cache.l1_cache.run_pending_tasks().await;
        assert!(cache.l1_cache.entry_count() > 0);
        let held = cache.l1_cache.weighted_size();
        assert!(held <= L1_MAX_BYTES, "{held} bytes held");
    }
}
