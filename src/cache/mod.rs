//! Cache for computed results: process memory (L1) in front of Redis (L2).
//!
//! Keys name the revision of the data a result was computed from, so entries are never
//! invalidated; they only expire. Redis is optional and may come and go while the service runs.

use crate::error::AppError;
use crate::redis_link::{Purpose, RedisLink};
use moka::future::Cache as MokaCache;
use moka::Expiry;
use serde::{de::DeserializeOwned, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// Upper bound on the L1 cache, counting key and value bytes.
const L1_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Longest wait for a cached value. An unresponsive Redis must cost less than recomputing.
const REDIS_READ_TIMEOUT: Duration = Duration::from_millis(250);

/// Longest wait for a write, which no request waits for and which can carry megabytes.
const REDIS_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct L1Entry {
    json: Arc<str>,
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
    l1: MokaCache<String, L1Entry>,
    l2: Option<Arc<RedisLink>>,
    ttl: Duration,
}

impl TieredCache {
    /// Values expire `ttl` after they were computed. Redis comes from `redis_url`, else from
    /// `REDIS_URL`; it is connected in the background.
    pub async fn new(redis_url: Option<&str>, ttl: Duration) -> Self {
        let l1 = MokaCache::builder()
            .max_capacity(L1_MAX_BYTES)
            .weigher(|key: &String, entry: &L1Entry| {
                u32::try_from(key.len() + entry.json.len()).unwrap_or(u32::MAX)
            })
            .expire_after(EntryTtl)
            .build();

        let purpose = Purpose {
            name: "cache",
            fallback: "caching per process",
        };
        let l2 = redis_url
            .map(String::from)
            .or_else(|| std::env::var("REDIS_URL").ok())
            .filter(|url| !url.trim().is_empty())
            .and_then(|url| {
                RedisLink::connect(&url, REDIS_READ_TIMEOUT, purpose)
                    .inspect_err(|e| warn!("{e}; caching per process"))
                    .ok()
            })
            .map(Arc::new);

        TieredCache { l1, l2, ttl }
    }

    /// Fetches a value from L1 or L2, computing it on a miss. Concurrent requests for one key
    /// share a single lookup and computation. The computation's error reaches the caller with
    /// its type intact and is not cached. A cached value that no longer decodes as `T` counts
    /// as a miss and is overwritten.
    pub async fn get_or_compute<T, F, Fut>(&self, key: &str, compute: F) -> Result<T, AppError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, AppError>>,
    {
        if let Some(entry) = self.l1.get(key).await {
            match serde_json::from_str::<T>(&entry.json) {
                Ok(value) => return Ok(value),
                Err(err) => {
                    warn!("Discarding undecodable L1 value for key {key}: {err}");
                    self.l1.invalidate(key).await;
                }
            }
        }

        let codec_error = |e: serde_json::Error| AppError::InternalServerError(e.to_string());
        let entry = self
            .l1
            .try_get_with(key.to_string(), async {
                if let Some(entry) = self.read_l2(key).await {
                    match serde_json::from_str::<T>(&entry.json) {
                        Ok(_) => {
                            debug!("L2 cache hit for key {key}");
                            return Ok(entry);
                        }
                        Err(err) => warn!("Ignoring undecodable L2 value for key {key}: {err}"),
                    }
                }

                debug!("Cache miss for key {key}");
                let value = compute().await?;
                let entry = L1Entry {
                    json: serde_json::to_string(&value).map_err(codec_error)?.into(),
                    ttl: self.ttl,
                };
                self.write_l2(key, &entry);
                Ok(entry)
            })
            .await
            .map_err(|e: Arc<AppError>| e.as_ref().clone())?;

        serde_json::from_str::<T>(&entry.json).map_err(codec_error)
    }

    /// An entry from Redis keeps the lifetime it has left there, so that passing through several
    /// processes never extends it.
    async fn read_l2(&self, key: &str) -> Option<L1Entry> {
        let (json, ttl_ms) = self
            .l2
            .as_ref()?
            .run(REDIS_READ_TIMEOUT, |mut conn| async move {
                redis::pipe()
                    .get(key)
                    .pttl(key)
                    .query_async::<_, (Option<String>, i64)>(&mut conn)
                    .await
            })
            .await?;
        // Negative: the key expired between the two commands.
        let ttl = Duration::from_millis(u64::try_from(ttl_ms).ok()?);
        Some(L1Entry {
            json: json?.into(),
            ttl: ttl.min(self.ttl),
        })
    }

    /// Writes in the background: the request that produced the value does not wait for Redis.
    fn write_l2(&self, key: &str, entry: &L1Entry) {
        let Some(l2) = self.l2.clone() else { return };
        let (key, entry) = (key.to_string(), entry.clone());
        tokio::spawn(async move {
            l2.run(REDIS_WRITE_TIMEOUT, |mut conn| async move {
                redis::cmd("SET")
                    .arg(key)
                    .arg(&*entry.json)
                    .arg("PX")
                    .arg(entry.ttl.as_millis() as u64)
                    .query_async::<_, ()>(&mut conn)
                    .await
            })
            .await;
        });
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
            let value = cache
                .get_or_compute(&format!("k{i}"), || async { Ok(mib.clone()) })
                .await;
            assert_eq!(value.unwrap().len(), mib.len());
        }
        cache.l1.run_pending_tasks().await;
        assert!(cache.l1.entry_count() > 0);
        let held = cache.l1.weighted_size();
        assert!(held <= L1_MAX_BYTES, "{held} bytes held");
    }

    #[tokio::test]
    async fn undecodable_cached_value_is_a_miss_and_is_overwritten() {
        let cache = TieredCache::new(None, Duration::from_secs(60)).await;
        cache
            .l1
            .insert(
                "k".to_string(),
                L1Entry {
                    json: "\"not a number\"".into(),
                    ttl: Duration::from_secs(60),
                },
            )
            .await;
        let recomputed = cache.get_or_compute("k", || async { Ok(42_u32) }).await;
        assert_eq!(recomputed.unwrap(), 42);
        assert_eq!(cache.l1.get("k").await.unwrap().json.as_ref(), "42");
    }

    #[tokio::test]
    async fn l1_entries_expire_after_their_own_ttl() {
        let cache = TieredCache::new(None, Duration::from_secs(60)).await;
        cache
            .l1
            .insert(
                "long".to_string(),
                L1Entry {
                    json: "1".into(),
                    ttl: Duration::from_secs(60),
                },
            )
            .await;
        cache
            .l1
            .insert(
                "short".to_string(),
                L1Entry {
                    json: "1".into(),
                    ttl: Duration::from_millis(50),
                },
            )
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        cache.l1.run_pending_tasks().await;
        assert!(cache.l1.get("long").await.is_some());
        assert!(cache.l1.get("short").await.is_none());
    }
}
