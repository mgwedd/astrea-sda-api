//! Shared limiter state in Redis.
//!
//! A supervisor task owns connecting. Requests only ever use a connection that is already up,
//! and wait at most `timeout` for it. The first error or timeout drops the connection, so later
//! requests skip Redis at no cost until the supervisor has a new one that answers in time.

use super::{sliding_window, token_bucket, Policy, RateLimitDecision};
use redis::aio::MultiplexedConnection;
use redis::{Client, RedisError, RedisResult, Script};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

/// Limit on TCP, TLS and AUTH together. Not on the request path.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause between connection attempts. Also caps how often a Redis that accepts connections but
/// stalls on scripts can cost requests a timeout.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

pub(super) struct RedisStore {
    link: Arc<Link>,
    timeout: Duration,
    sliding_window: Script,
    token_bucket: Script,
    supervisor: JoinHandle<()>,
}

/// The current connection, shared between requests and the supervisor.
#[derive(Default)]
struct Link {
    state: Mutex<LinkState>,
    lost: Notify,
}

#[derive(Default)]
struct LinkState {
    conn: Option<MultiplexedConnection>,
    /// Counts connections, so that a late failure on an old one cannot drop its successor.
    generation: u64,
}

impl Link {
    fn state(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn current(&self) -> Option<(MultiplexedConnection, u64)> {
        let state = self.state();
        state.conn.clone().map(|conn| (conn, state.generation))
    }

    fn install(&self, conn: MultiplexedConnection) {
        let mut state = self.state();
        state.conn = Some(conn);
        state.generation += 1;
    }

    /// Drops the connection of `generation`. True for the first caller to report it.
    fn drop_connection(&self, generation: u64) -> bool {
        let mut state = self.state();
        if state.generation != generation || state.conn.take().is_none() {
            return false;
        }
        self.lost.notify_one();
        true
    }
}

impl RedisStore {
    pub(super) fn connect(url: &str, timeout: Duration) -> Result<Self, String> {
        let client = Client::open(url).map_err(|e| format!("REDIS_URL is not valid: {e}"))?;
        let link = Arc::new(Link::default());
        let server = crate::config::redact_url(url);
        Ok(Self {
            supervisor: tokio::spawn(supervise(client, server, link.clone(), timeout)),
            link,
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
        let (conn, generation) = self.link.current()?;
        let failure = match timeout(self.timeout, self.run(conn, policy, scope, client)).await {
            Ok(Ok(decision)) => return Some(decision),
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("no answer within {:?}", self.timeout),
        };
        if self.link.drop_connection(generation) {
            tracing::warn!(
                "Redis rate limiter failed ({failure}); enforcing limits per process until it recovers"
            );
        }
        None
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

impl Drop for RedisStore {
    fn drop(&mut self) {
        self.supervisor.abort();
    }
}

/// Keeps `link` connected: retries until Redis answers, then waits for the connection to fail.
async fn supervise(client: Client, server: String, link: Arc<Link>, request_timeout: Duration) {
    let mut reported = false;
    loop {
        match open(&client, request_timeout).await {
            Ok(conn) => {
                link.install(conn);
                tracing::info!("Rate limits shared through Redis at {server}");
                reported = false;
                link.lost.notified().await;
            }
            Err(e) if !reported => {
                tracing::warn!(
                    "Redis at {server} unavailable for rate limiting ({e}); enforcing limits per process and retrying"
                );
                reported = true;
            }
            Err(_) => {}
        }
        sleep(RECONNECT_DELAY).await;
    }
}

/// Connects, and accepts the connection only if it answers as fast as requests need it to.
async fn open(client: &Client, request_timeout: Duration) -> Result<MultiplexedConnection, String> {
    let mut conn = timeout(CONNECT_TIMEOUT, client.get_multiplexed_async_connection())
        .await
        .map_err(|_| format!("no connection within {CONNECT_TIMEOUT:?}"))?
        .map_err(|e| e.to_string())?;
    let ping: RedisResult<()> = timeout(
        request_timeout,
        redis::cmd("PING").query_async::<_, ()>(&mut conn),
    )
    .await
    .map_err(|_| format!("no answer within {request_timeout:?}"))?;
    ping.map_err(|e| e.to_string())?;
    Ok(conn)
}
