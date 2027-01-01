//! Single use of a client assertion, shared by every process that can share storage.
//!
//! PostgreSQL when this process already has that pool, otherwise Redis when `REDIS_URL` is set.
//! With neither, the memory of this process is the only record, which a second instance cannot see.

use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::auth::clients::{ReplayCache, Spend};
use crate::redis_link::{Purpose, RedisLink};

const REDIS_TIMEOUT: Duration = Duration::from_millis(250);
/// How much longer than the assertion itself a shared record is kept. An assertion is accepted
/// until the end of its last second by the clock of this host, which need not be the store's.
const KEEP_MARGIN_SECS: u64 = 60;

pub(crate) struct ReplayStore {
    backend: Backend,
}

enum Backend {
    Postgres(PgPool),
    Redis(RedisLink),
    Memory(Mutex<HashMap<String, ReplayCache>>),
}

impl ReplayStore {
    pub(crate) fn postgres(pool: PgPool) -> Self {
        Self {
            backend: Backend::Postgres(pool),
        }
    }

    /// Fails only when `url` is not a Redis URL. Connecting happens in the background.
    pub(crate) fn redis(url: &str) -> Result<Self, String> {
        let link = RedisLink::connect(
            url,
            REDIS_TIMEOUT,
            Purpose {
                name: "assertion replay",
                fallback: "refusing token exchange",
            },
        )?;
        Ok(Self {
            backend: Backend::Redis(link),
        })
    }

    pub(crate) fn memory() -> Self {
        Self {
            backend: Backend::Memory(Mutex::new(HashMap::new())),
        }
    }

    /// `valid_until` is the unix time after which the assertion itself is rejected.
    /// `Err` means the shared store could not be reached: the caller must refuse, because
    /// accepting would let the same assertion succeed on every instance.
    pub(crate) async fn spend(
        &self,
        client_id: &str,
        jti: &str,
        valid_until: u64,
        now: u64,
    ) -> Result<Spend, String> {
        match &self.backend {
            Backend::Postgres(pool) => spend_postgres(pool, client_id, jti, valid_until).await,
            Backend::Redis(link) => spend_redis(link, client_id, jti, valid_until, now).await,
            Backend::Memory(entries) => Ok(spend_memory(entries, client_id, jti, valid_until, now)),
        }
    }
}

async fn spend_postgres(
    pool: &PgPool,
    client_id: &str,
    jti: &str,
    valid_until: u64,
) -> Result<Spend, String> {
    let expires = valid_until
        .checked_add(KEEP_MARGIN_SECS)
        .and_then(|secs| i64::try_from(secs).ok())
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .ok_or_else(|| "assertion expiry is not a real time".to_string())?;
    let inserted = sqlx::query(
        "WITH removed AS (DELETE FROM used_assertions WHERE expires_at <= NOW() RETURNING 1) \
         INSERT INTO used_assertions (client_id, jti, expires_at) VALUES ($1, $2, $3) \
         ON CONFLICT DO NOTHING",
    )
    .bind(client_id)
    .bind(jti)
    .bind(expires)
    .execute(pool)
    .await
    .map_err(|e| format!("assertion store: {e}"))?;
    Ok(if inserted.rows_affected() == 1 {
        Spend::Fresh
    } else {
        Spend::Replayed
    })
}

async fn spend_redis(
    link: &RedisLink,
    client_id: &str,
    jti: &str,
    valid_until: u64,
    now: u64,
) -> Result<Spend, String> {
    let ttl = valid_until.saturating_sub(now) + KEEP_MARGIN_SECS;
    let key = format!("astrea:assertion:{{{client_id}}}:{jti}");
    // `SET NX` answers nil when the key is already there, and that is a replay.
    let stored = link
        .run(REDIS_TIMEOUT, |mut conn| async move {
            redis::cmd("SET")
                .arg(key)
                .arg("1")
                .arg("EX")
                .arg(ttl)
                .arg("NX")
                .query_async::<_, Option<String>>(&mut conn)
                .await
        })
        .await;
    match stored {
        Some(Some(_)) => Ok(Spend::Fresh),
        Some(None) => Ok(Spend::Replayed),
        None => Err("assertion store is unavailable".into()),
    }
}

fn spend_memory(
    entries: &Mutex<HashMap<String, ReplayCache>>,
    client_id: &str,
    jti: &str,
    valid_until: u64,
    now: u64,
) -> Spend {
    let mut entries = entries.lock().unwrap_or_else(PoisonError::into_inner);
    entries
        .entry(client_id.to_string())
        .or_insert_with(|| ReplayCache::new(10_000))
        .spend(jti, valid_until, now)
}
