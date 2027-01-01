//! Request rate limiting.
//!
//! Every request is charged to an in-process table first ([`local::LocalStore`]). If that allows
//! it and Redis is connected, the Redis script decides, so the budget is shared by all replicas.
//! If Redis is unconfigured, unreachable or slower than the configured timeout, the in-process
//! decision stands: limits are per replica instead of global, but never absent. Because the local
//! table is always charged, losing Redis does not hand clients a fresh budget, and a client that
//! is already over its limit costs no Redis round trip.
//!
//! There are two independent budgets, both keyed on the client address: `auth` for the credential
//! endpoints and `api` for everything else.
//!
//! Algorithms (`RATE_LIMIT_ALGORITHM`), each with an in-process and a Lua implementation side by
//! side: [`sliding_window`] (default) and [`token_bucket`].

pub mod local;
pub mod middleware;
mod redis_store;
pub mod sliding_window;
pub mod token_bucket;

use local::LocalStore;
use redis_store::RedisStore;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// Clients tracked per budget in each process. Fixed at startup; see [`LocalStore`].
const LOCAL_CLIENT_CAPACITY: usize = 65_536;

/// Longest window, and longest time a token bucket may take to refill.
const MAX_WINDOW_SECS: u32 = 86_400;

/// Result of a rate limit check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitDecision {
    /// Whether the request is allowed.
    pub allowed: bool,
    /// Requests left in the current window or bucket.
    pub remaining: u64,
    /// Window limit or bucket capacity.
    pub limit: u64,
    /// For a denied request, how long until one would be allowed (whole seconds, at least 1).
    pub retry_after: Option<Duration>,
}

/// An algorithm with its parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Policy {
    SlidingWindow { limit: u32, window_secs: u32 },
    TokenBucket { capacity: u32, refill_per_sec: f64 },
}

impl Policy {
    pub fn algorithm_name(&self) -> &'static str {
        match self {
            Self::SlidingWindow { .. } => "sliding_window",
            Self::TokenBucket { .. } => "token_bucket",
        }
    }

    fn validate(&self) -> Result<(), String> {
        match *self {
            Self::SlidingWindow { limit, window_secs } => {
                if limit == 0 {
                    return Err("rate limit must be greater than 0".into());
                }
                if window_secs == 0 || window_secs > MAX_WINDOW_SECS {
                    return Err(format!(
                        "rate limit window must be 1 to {MAX_WINDOW_SECS} seconds"
                    ));
                }
            }
            Self::TokenBucket {
                capacity,
                refill_per_sec,
            } => {
                if capacity == 0 {
                    return Err("rate limit must be greater than 0".into());
                }
                if !refill_per_sec.is_finite() || refill_per_sec <= 0.0 {
                    return Err("rate limit refill rate must be a positive finite number".into());
                }
                if f64::from(capacity) / refill_per_sec > f64::from(MAX_WINDOW_SECS) {
                    return Err(format!(
                        "rate limit refill rate {refill_per_sec}/s takes more than {MAX_WINDOW_SECS} seconds to refill {capacity} tokens"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whole seconds to advertise in `Retry-After` for a wait of `secs`: strictly later than the
/// moment a request becomes admissible, so a client that honours it is not refused again.
fn retry_after(secs: f64) -> Duration {
    Duration::from_secs((secs.max(0.0) + 1e-3).floor() as u64 + 1)
}

/// Rate limiter settings.
#[derive(Debug, Clone, PartialEq)]
pub struct RateLimitConfig {
    /// Budget for the general API.
    pub api: Policy,
    /// Budget for login, signup and token exchange.
    pub auth: Policy,
    /// Prefix of every Redis key.
    pub key_prefix: String,
    /// Number of reverse proxies in front of the service that append to `X-Forwarded-For`.
    /// 0 ignores the header and uses the socket peer.
    pub trusted_proxy_hops: usize,
    /// Longest a request waits for Redis before the in-process decision is used.
    pub redis_timeout: Duration,
}

impl RateLimitConfig {
    /// Reads and validates the process environment.
    ///
    /// | Variable                        | Default          | Description                                     |
    /// |---------------------------------|------------------|-------------------------------------------------|
    /// | `RATE_LIMIT_ALGORITHM`          | `SLIDING_WINDOW` | `SLIDING_WINDOW` or `TOKEN_BUCKET`              |
    /// | `RATE_LIMIT_MAX`                | `100`            | API requests per window / bucket capacity       |
    /// | `RATE_LIMIT_WINDOW_SECS`        | `60`             | API window, 1 to 86400                          |
    /// | `RATE_LIMIT_REFILL_RATE`        | max / window     | API tokens per second (token bucket)            |
    /// | `RATE_LIMIT_AUTH_MAX`           | `10`             | Login, signup and token requests per window     |
    /// | `RATE_LIMIT_AUTH_WINDOW_SECS`   | `60`             | Auth window, 1 to 86400                         |
    /// | `RATE_LIMIT_TRUSTED_PROXY_HOPS` | `0`              | Proxies that append to `X-Forwarded-For`, 0-255 |
    /// | `RATE_LIMIT_REDIS_TIMEOUT_MS`   | `250`            | Redis time limit per request, 1 to 5000         |
    /// | `RATE_LIMIT_PREFIX`             | `rl:`            | Redis key prefix                                |
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Same as `from_env`, over any key lookup, so tests never touch the process environment.
    /// Unset or blank means the default; anything else that is not valid is an error.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        for retired in ["RATE_LIMIT_TRUST_FORWARDED_FOR", "TRUST_FORWARDED_FOR"] {
            if lookup(retired).is_some_and(|v| !v.trim().is_empty()) {
                return Err(format!(
                    "{retired} is no longer supported: set RATE_LIMIT_TRUSTED_PROXY_HOPS to the number of proxies in front of the service"
                ));
            }
        }

        let max: u32 = parsed(&lookup, "RATE_LIMIT_MAX", 100)?;
        let window_secs: u32 = parsed(&lookup, "RATE_LIMIT_WINDOW_SECS", 60)?;
        let auth_max: u32 = parsed(&lookup, "RATE_LIMIT_AUTH_MAX", 10)?;
        let auth_window_secs: u32 = parsed(&lookup, "RATE_LIMIT_AUTH_WINDOW_SECS", 60)?;

        let window = |limit, window_secs| Policy::SlidingWindow { limit, window_secs };
        let bucket = |capacity, refill_per_sec| Policy::TokenBucket {
            capacity,
            refill_per_sec,
        };
        // Checked for both algorithms: the variables are wrong whichever one reads them.
        let checked = |policy: Policy, vars: &str| {
            policy
                .validate()
                .map(|()| policy)
                .map_err(|e| format!("{vars}: {e}"))
        };
        let api_window = checked(
            window(max, window_secs),
            "RATE_LIMIT_MAX / RATE_LIMIT_WINDOW_SECS",
        )?;
        let auth_window = checked(
            window(auth_max, auth_window_secs),
            "RATE_LIMIT_AUTH_MAX / RATE_LIMIT_AUTH_WINDOW_SECS",
        )?;
        let refill = parsed(
            &lookup,
            "RATE_LIMIT_REFILL_RATE",
            f64::from(max) / f64::from(window_secs),
        )?;
        let api_bucket = checked(bucket(max, refill), "RATE_LIMIT_REFILL_RATE")?;
        let auth_bucket = bucket(auth_max, f64::from(auth_max) / f64::from(auth_window_secs));

        let algorithm = parsed(
            &lookup,
            "RATE_LIMIT_ALGORITHM",
            "SLIDING_WINDOW".to_string(),
        )?;
        let (api, auth) = match algorithm.to_ascii_uppercase().as_str() {
            "SLIDING_WINDOW" => (api_window, auth_window),
            "TOKEN_BUCKET" => (api_bucket, auth_bucket),
            _ => {
                return Err(format!(
                    "RATE_LIMIT_ALGORITHM={algorithm:?}: expected SLIDING_WINDOW or TOKEN_BUCKET"
                ))
            }
        };

        let redis_timeout_ms: u64 = parsed(&lookup, "RATE_LIMIT_REDIS_TIMEOUT_MS", 250)?;
        if !(1..=5000).contains(&redis_timeout_ms) {
            return Err("RATE_LIMIT_REDIS_TIMEOUT_MS must be 1 to 5000".into());
        }

        Ok(Self {
            api,
            auth,
            key_prefix: parsed(&lookup, "RATE_LIMIT_PREFIX", "rl:".to_string())?,
            trusted_proxy_hops: parsed::<u8>(&lookup, "RATE_LIMIT_TRUSTED_PROXY_HOPS", 0)?.into(),
            redis_timeout: Duration::from_millis(redis_timeout_ms),
        })
    }
}

fn parsed<T: FromStr>(
    lookup: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: T,
) -> Result<T, String> {
    match lookup(key).as_deref().map(str::trim) {
        None | Some("") => Ok(default),
        Some(v) => v.parse().map_err(|_| format!("{key}={v:?} is not valid")),
    }
}

/// One budget: a policy enforced per client address.
pub struct RateLimiter {
    policy: Policy,
    trusted_proxy_hops: usize,
    /// Prefix of this budget's Redis keys.
    scope: String,
    local: LocalStore,
    redis: Option<Arc<RedisStore>>,
}

impl RateLimiter {
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Charges one request to `client`.
    pub async fn check(&self, client: IpAddr) -> RateLimitDecision {
        let local = self.local.check(client);
        if !local.allowed {
            return local;
        }
        match &self.redis {
            Some(redis) => redis
                .check(&self.policy, &self.scope, client)
                .await
                .unwrap_or(local),
            None => local,
        }
    }
}

/// The limiter applied to a group of routes; `None` only in [`RateLimits::disabled`].
pub type RouteLimiter = Option<Arc<RateLimiter>>;

/// The service's two budgets.
#[derive(Clone)]
pub struct RateLimits {
    pub api: RouteLimiter,
    pub auth: RouteLimiter,
}

impl RateLimits {
    /// Builds both budgets. An unusable `redis_url` is an error; a Redis that is merely down is
    /// not: it is retried in the background while the in-process limits apply.
    ///
    /// With a `redis_url`, must be called from within a Tokio runtime.
    pub fn new(config: RateLimitConfig, redis_url: Option<&str>) -> Result<Self, String> {
        Self::with_clock(config, redis_url, local::monotonic_clock())
    }

    /// As `new`, with the in-process limiter reading time from `clock`.
    pub fn with_clock(
        config: RateLimitConfig,
        redis_url: Option<&str>,
        clock: local::Clock,
    ) -> Result<Self, String> {
        config.api.validate()?;
        config.auth.validate()?;

        let redis = match redis_url.map(str::trim).filter(|u| !u.is_empty()) {
            Some(url) => Some(Arc::new(RedisStore::connect(url, config.redis_timeout)?)),
            None => {
                tracing::info!("REDIS_URL not set: rate limits are enforced per process");
                None
            }
        };
        let budget = |policy: Policy, name: &str| {
            Some(Arc::new(RateLimiter {
                policy,
                trusted_proxy_hops: config.trusted_proxy_hops,
                scope: format!("{}{name}:", config.key_prefix),
                local: LocalStore::new(policy, LOCAL_CLIENT_CAPACITY, clock.clone()),
                redis: redis.clone(),
            }))
        };
        Ok(Self {
            api: budget(config.api, "api"),
            auth: budget(config.auth, "auth"),
        })
    }

    /// No limits, for routers driven directly by tests, which have no socket peer to key on.
    /// No configuration leads here.
    pub fn disabled() -> Self {
        Self {
            api: None,
            auth: None,
        }
    }
}
