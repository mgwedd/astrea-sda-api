//! A Redis connection that requests never wait for.
//!
//! A supervisor task owns connecting. Requests only ever use a connection that is already up,
//! and wait at most a fixed time for it. The first error or timeout drops the connection, so
//! later requests skip Redis at no cost until the supervisor has a new one that answers in time.

use redis::aio::MultiplexedConnection;
use redis::{Client, RedisResult};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

/// Limit on TCP, TLS and AUTH together. Not on the request path.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Pause between connection attempts. Also caps how often a Redis that accepts connections but
/// stalls on commands can cost requests a timeout.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// What a link is for, as shown in the log.
#[derive(Clone, Copy)]
pub(crate) struct Purpose {
    pub name: &'static str,
    /// What happens while Redis is away.
    pub fallback: &'static str,
}

pub(crate) struct RedisLink {
    shared: Arc<Shared>,
    purpose: Purpose,
    supervisor: JoinHandle<()>,
}

/// The current connection, shared between requests and the supervisor.
#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    lost: Notify,
}

#[derive(Default)]
struct State {
    conn: Option<MultiplexedConnection>,
    /// Counts connections, so that a late failure on an old one cannot drop its successor.
    generation: u64,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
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

impl RedisLink {
    /// Starts connecting in the background. A new connection has to answer within
    /// `reply_timeout` to be used. Fails only on an invalid URL.
    pub(crate) fn connect(
        url: &str,
        reply_timeout: Duration,
        purpose: Purpose,
    ) -> Result<Self, String> {
        let client = Client::open(url).map_err(|e| format!("REDIS_URL is not valid: {e}"))?;
        let server = crate::config::redact_url(url);
        let shared = Arc::new(Shared::default());
        Ok(Self {
            supervisor: tokio::spawn(supervise(
                client,
                server,
                shared.clone(),
                reply_timeout,
                purpose,
            )),
            shared,
            purpose,
        })
    }

    /// Runs `command`, or returns `None` if Redis is away or does not answer within `limit`.
    pub(crate) async fn run<T, F, Fut>(&self, limit: Duration, command: F) -> Option<T>
    where
        F: FnOnce(MultiplexedConnection) -> Fut,
        Fut: Future<Output = RedisResult<T>>,
    {
        let (conn, generation) = self.shared.current()?;
        let failure = match timeout(limit, command(conn)).await {
            Ok(Ok(value)) => return Some(value),
            Ok(Err(e)) => e.to_string(),
            Err(_) => format!("no answer within {limit:?}"),
        };
        if self.shared.drop_connection(generation) {
            let Purpose { name, fallback } = self.purpose;
            tracing::warn!("Redis {name} failed ({failure}); {fallback} until it recovers");
        }
        None
    }
}

impl Drop for RedisLink {
    fn drop(&mut self) {
        self.supervisor.abort();
    }
}

/// Keeps the link connected: retries until Redis answers, then waits for the connection to fail.
async fn supervise(
    client: Client,
    server: String,
    shared: Arc<Shared>,
    reply_timeout: Duration,
    Purpose { name, fallback }: Purpose,
) {
    let mut reported = false;
    loop {
        match open(&client, reply_timeout).await {
            Ok(conn) => {
                shared.install(conn);
                tracing::info!("Redis {name} connected to {server}");
                reported = false;
                shared.lost.notified().await;
            }
            Err(e) if !reported => {
                tracing::warn!("Redis {name}: {server} unavailable ({e}); {fallback} and retrying");
                reported = true;
            }
            Err(_) => {}
        }
        sleep(RECONNECT_DELAY).await;
    }
}

/// Connects, and accepts the connection only if it answers as fast as requests need it to.
async fn open(client: &Client, reply_timeout: Duration) -> Result<MultiplexedConnection, String> {
    let mut conn = timeout(CONNECT_TIMEOUT, client.get_multiplexed_async_connection())
        .await
        .map_err(|_| format!("no connection within {CONNECT_TIMEOUT:?}"))?
        .map_err(|e| e.to_string())?;
    let ping: RedisResult<()> = timeout(
        reply_timeout,
        redis::cmd("PING").query_async::<_, ()>(&mut conn),
    )
    .await
    .map_err(|_| format!("no answer within {reply_timeout:?}"))?;
    ping.map_err(|e| e.to_string())?;
    Ok(conn)
}
