//! Token bucket.
//!
//! A bucket holds up to `capacity` tokens and refills continuously at `refill_per_sec`. Each
//! request takes one token, so bursts up to the capacity are allowed while the average rate is
//! held to the refill rate.
//!
//! Reference: <https://redis.io/tutorials/howtos/ratelimiting/#4-token-bucket>

use super::{retry_after, RateLimitDecision};

/// Atomic Lua script, equivalent to [`Bucket::take`].
///
/// KEYS[1] = hash with fields `tokens` and `last_refill`; absent means a full bucket
/// ARGV[1] = capacity
/// ARGV[2] = tokens per second
/// ARGV[3] = caller's time in seconds. Replica clocks differ slightly, so a time behind
///           `last_refill` adds nothing and never moves `last_refill` back.
///
/// The key expires once the bucket would be full again.
///
/// Returns `{allowed (0|1), tokens left (string, fractional)}`
pub const TOKEN_BUCKET_SCRIPT: &str = r#"
local key = KEYS[1]
local max_tokens = tonumber(ARGV[1])
local refill_rate = tonumber(ARGV[2])
local now = tonumber(ARGV[3])

local data = redis.call('HMGET', key, 'tokens', 'last_refill')
local tokens = tonumber(data[1] or '') or max_tokens
local last_refill = tonumber(data[2] or '') or now

now = math.max(now, last_refill)
tokens = math.min(max_tokens, tokens + (now - last_refill) * refill_rate)

local allowed = 0
if tokens >= 1 then
    tokens = tokens - 1
    allowed = 1
end

redis.call('HSET', key, 'tokens', tostring(tokens), 'last_refill', string.format('%.6f', now))
redis.call('EXPIRE', key, math.ceil(max_tokens / refill_rate) + 1)

return { allowed, tostring(tokens) }
"#;

/// One client's bucket.
#[derive(Debug, Clone, Copy)]
pub(super) struct Bucket {
    capacity: u32,
    refill_per_sec: f64,
    tokens: f64,
    last_refill: f64,
}

impl Bucket {
    pub(super) fn new(now: f64, capacity: u32, refill_per_sec: f64) -> Self {
        Self {
            capacity,
            refill_per_sec,
            tokens: f64::from(capacity),
            last_refill: now,
        }
    }

    fn refill(&mut self, now: f64) {
        let now = now.max(self.last_refill);
        self.tokens = (self.tokens + (now - self.last_refill) * self.refill_per_sec)
            .min(self.capacity.into());
        self.last_refill = now;
    }

    /// Share of the capacity in use at `now`; 0 for an idle client.
    pub(super) fn usage(mut self, now: f64) -> f64 {
        self.refill(now);
        1.0 - self.tokens / f64::from(self.capacity)
    }

    pub(super) fn take(&mut self, now: f64) -> RateLimitDecision {
        self.refill(now);
        let allowed = self.tokens >= 1.0;
        if allowed {
            self.tokens -= 1.0;
        }
        decision(allowed, self.tokens, self.capacity, self.refill_per_sec)
    }
}

pub(super) fn decision(
    allowed: bool,
    tokens: f64,
    capacity: u32,
    refill_per_sec: f64,
) -> RateLimitDecision {
    RateLimitDecision {
        allowed,
        remaining: tokens.max(0.0) as u64,
        limit: u64::from(capacity),
        retry_after: (!allowed).then(|| retry_after((1.0 - tokens) / refill_per_sec)),
    }
}
