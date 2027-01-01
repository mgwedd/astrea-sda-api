//! Shared limiter state in Redis.

use super::{sliding_window, token_bucket, Policy, RateLimitDecision};
use crate::redis_link::{Purpose, RedisLink};
use redis::aio::MultiplexedConnection;
use redis::{RedisError, Script};
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) struct RedisStore {
    link: RedisLink,
    timeout: Duration,
    sliding_window: Script,
    token_bucket: Script,
}

impl RedisStore {
    pub(super) fn connect(url: &str, timeout: Duration) -> Result<Self, String> {
        let purpose = Purpose {
            name: "rate limiter",
            fallback: "enforcing limits per process",
        };
        Ok(Self {
            link: RedisLink::connect(url, timeout, purpose)?,
            timeout,
            sliding_window: Script::new(sliding_window::SLIDING_WINDOW_SCRIPT),
            token_bucket: Script::new(token_bucket::TOKEN_BUCKET_SCRIPT),
        })
    }

    /// Charges one request to `client`, or `None` if Redis cannot answer in time.
    pub(super) async fn check(
        &self,
        policy: &Policy,
        scope: &str,
        client: IpAddr,
    ) -> Option<RateLimitDecision> {
        self.link
            .run(self.timeout, |conn| self.run(conn, policy, scope, client))
            .await
    }

    async fn run(
        &self,
        mut conn: MultiplexedConnection,
        policy: &Policy,
        scope: &str,
        client: IpAddr,
    ) -> Result<RateLimitDecision, RedisError> {
        // Wall clock: replicas have to agree on the window.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        match *policy {
            Policy::SlidingWindow { limit, window_secs } => {
                let (index, elapsed) = sliding_window::position(now, window_secs);
                // The {hash tag} keeps both keys in one Redis Cluster slot.
                let key = |index: u64| format!("{{{scope}sw:{client}}}:{index}");
                let (allowed, remaining, current, previous): (bool, u64, u32, u32) = self
                    .sliding_window
                    .key(key(index))
                    .key(key(index.saturating_sub(1)))
                    .arg(limit)
                    .arg(window_secs)
                    .arg(elapsed)
                    .invoke_async(&mut conn)
                    .await?;
                Ok(sliding_window::decision(
                    allowed,
                    remaining,
                    limit,
                    window_secs,
                    elapsed,
                    current,
                    previous,
                ))
            }
            Policy::TokenBucket {
                capacity,
                refill_per_sec,
            } => {
                let (allowed, tokens): (bool, f64) = self
                    .token_bucket
                    .key(format!("{scope}tb:{client}"))
                    .arg(capacity)
                    .arg(refill_per_sec)
                    .arg(now)
                    .invoke_async(&mut conn)
                    .await?;
                Ok(token_bucket::decision(
                    allowed,
                    tokens,
                    capacity,
                    refill_per_sec,
                ))
            }
        }
    }
}
