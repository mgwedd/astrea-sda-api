//! Sliding window counter.
//!
//! Blends two fixed-window counters into an estimate of a true sliding window:
//! `previous * (1 - elapsed) + current`, where `elapsed` is the fraction of the current window
//! that has passed. This removes the double burst a fixed window allows at its boundary. A
//! denied request is not counted.
//!
//! Reference: <https://redis.io/tutorials/howtos/ratelimiting/#3-sliding-window-counter>

use super::{retry_after, RateLimitDecision};

/// Atomic Lua script, equivalent to [`Window::take`].
///
/// KEYS[1] = current window counter key
/// KEYS[2] = previous window counter key
/// ARGV[1] = limit
/// ARGV[2] = window in seconds
/// ARGV[3] = elapsed (0.0 to 1.0, fraction into the current window)
///
/// Returns `{allowed (0|1), remaining, current_count, previous_count}`
pub const SLIDING_WINDOW_SCRIPT: &str = r#"
local current_key = KEYS[1]
local previous_key = KEYS[2]
local max_requests = tonumber(ARGV[1])
local window_seconds = tonumber(ARGV[2])
local elapsed = tonumber(ARGV[3])

local prev_count = tonumber(redis.call('GET', previous_key) or '0') or 0
local current_count = tonumber(redis.call('GET', current_key) or '0') or 0

local weighted_prev = prev_count * (1 - elapsed)

if weighted_prev + current_count >= max_requests then
    return { 0, 0, current_count, prev_count }
end

local new_count = redis.call('INCR', current_key)
if new_count == 1 then
    redis.call('EXPIRE', current_key, window_seconds * 2)
end

local remaining = math.max(0, math.floor(max_requests - weighted_prev - new_count))

return { 1, remaining, new_count, prev_count }
"#;

/// Splits a time in seconds into a window index and the fraction elapsed within it.
pub(super) fn position(now: f64, window_secs: u32) -> (u64, f64) {
    let windows = now / f64::from(window_secs);
    (windows.floor() as u64, windows.fract())
}

/// One client's counters.
#[derive(Debug, Clone, Copy)]
pub(super) struct Window {
    limit: u32,
    window_secs: u32,
    index: u64,
    current: u32,
    previous: u32,
}

impl Window {
    pub(super) fn new(now: f64, limit: u32, window_secs: u32) -> Self {
        Self {
            limit,
            window_secs,
            index: position(now, window_secs).0,
            current: 0,
            previous: 0,
        }
    }

    /// Rolls the counters forward to `now` and returns the elapsed fraction. A `now` that is
    /// slightly behind (a concurrent request already rolled the window) counts as the start of
    /// the current window.
    fn advance(&mut self, now: f64) -> f64 {
        let (index, elapsed) = position(now, self.window_secs);
        if index < self.index {
            return 0.0;
        }
        if index > self.index {
            self.previous = if index == self.index + 1 {
                self.current
            } else {
                0
            };
            self.current = 0;
            self.index = index;
        }
        elapsed
    }

    fn estimate(&self, elapsed: f64) -> f64 {
        f64::from(self.previous) * (1.0 - elapsed) + f64::from(self.current)
    }

    /// Share of the limit in use at `now`; 0 for an idle client.
    pub(super) fn usage(mut self, now: f64) -> f64 {
        let elapsed = self.advance(now);
        self.estimate(elapsed) / f64::from(self.limit)
    }

    pub(super) fn take(&mut self, now: f64) -> RateLimitDecision {
        let elapsed = self.advance(now);
        let allowed = self.estimate(elapsed) < f64::from(self.limit);
        if allowed {
            self.current += 1;
        }
        let remaining = (f64::from(self.limit) - self.estimate(elapsed)).max(0.0) as u64;
        decision(
            allowed,
            remaining,
            self.limit,
            self.window_secs,
            elapsed,
            self.current,
            self.previous,
        )
    }
}

pub(super) fn decision(
    allowed: bool,
    remaining: u64,
    limit: u32,
    window_secs: u32,
    elapsed: f64,
    current: u32,
    previous: u32,
) -> RateLimitDecision {
    RateLimitDecision {
        allowed,
        remaining,
        limit: u64::from(limit),
        retry_after: (!allowed).then(|| {
            let limit = f64::from(limit);
            let current = f64::from(current);
            // Fraction of a window until the estimate drops below the limit.
            let wait = if current < limit {
                // The previous window's weight has to decay far enough.
                1.0 - (limit - current) / f64::from(previous).max(1.0) - elapsed
            } else {
                // The current window has to end, then decay in turn.
                (1.0 - elapsed) + (1.0 - limit / current)
            };
            retry_after(wait * f64::from(window_secs))
        }),
    }
}
