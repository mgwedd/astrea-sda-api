//! In-process limiter state: a fixed-size, set-associative table.
//!
//! All memory is allocated at startup, so no number of distinct clients can grow it. A client
//! hashes (with a per-process random seed) to one set of [`WAYS`] slots behind its own mutex;
//! a check is a scan of that set, with no allocation and nothing held across an await.
//!
//! When a set is full, the client using the smallest share of its budget is replaced. Idle
//! clients therefore go first, and a throttled client cannot clear its own record by flooding
//! the table from fresh addresses: those barely used entries evict each other.

use super::{sliding_window::Window, token_bucket::Bucket, Policy, RateLimitDecision};
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Slots per set.
const WAYS: usize = 8;

/// Time source: any non-decreasing duration since a fixed origin.
pub type Clock = Arc<dyn Fn() -> Duration + Send + Sync>;

/// Time since this call; unaffected by changes to the system clock.
pub fn monotonic_clock() -> Clock {
    let origin = Instant::now();
    Arc::new(move || origin.elapsed())
}

#[derive(Clone, Copy)]
enum Usage {
    Window(Window),
    Bucket(Bucket),
}

impl Usage {
    fn new(policy: Policy, now: f64) -> Self {
        match policy {
            Policy::SlidingWindow { limit, window_secs } => {
                Self::Window(Window::new(now, limit, window_secs))
            }
            Policy::TokenBucket {
                capacity,
                refill_per_sec,
            } => Self::Bucket(Bucket::new(now, capacity, refill_per_sec)),
        }
    }

    fn take(&mut self, now: f64) -> RateLimitDecision {
        match self {
            Self::Window(w) => w.take(now),
            Self::Bucket(b) => b.take(now),
        }
    }

    /// Share of the budget in use at `now`; 0 for an idle client.
    fn share(self, now: f64) -> f64 {
        match self {
            Self::Window(w) => w.usage(now),
            Self::Bucket(b) => b.usage(now),
        }
    }
}

#[derive(Clone, Copy)]
struct Slot {
    client: IpAddr,
    usage: Usage,
}

type Set = [Option<Slot>; WAYS];

pub struct LocalStore {
    policy: Policy,
    clock: Clock,
    hasher: RandomState,
    sets: Box<[Mutex<Set>]>,
}

impl LocalStore {
    /// `capacity` is rounded up to a whole number of sets.
    pub fn new(policy: Policy, capacity: usize, clock: Clock) -> Self {
        let sets = capacity.div_ceil(WAYS).max(1);
        Self {
            policy,
            clock,
            hasher: RandomState::new(),
            sets: (0..sets).map(|_| Mutex::new([None; WAYS])).collect(),
        }
    }

    /// Charges one request to `client`.
    pub fn check(&self, client: IpAddr) -> RateLimitDecision {
        let now = (self.clock)().as_secs_f64();
        let index = self.hasher.hash_one(client) as usize % self.sets.len();
        // The set is valid at every point, so a poisoned lock is safe to keep using.
        let mut set = self.sets[index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if let Some(slot) = set.iter_mut().flatten().find(|s| s.client == client) {
            return slot.usage.take(now);
        }
        let mut usage = Usage::new(self.policy, now);
        let decision = usage.take(now);
        let way = least_used(&set, now);
        set[way] = Some(Slot { client, usage });
        decision
    }

    /// Number of clients currently held.
    pub fn len(&self) -> usize {
        self.sets
            .iter()
            .map(|set| {
                let set = set.lock().unwrap_or_else(PoisonError::into_inner);
                set.iter().flatten().count()
            })
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The way to give to a new client: a free one, else the one whose client has used the smallest
/// share of its budget.
fn least_used(set: &Set, now: f64) -> usize {
    let mut least = (0, f64::INFINITY);
    for (way, slot) in set.iter().enumerate() {
        let Some(slot) = slot else { return way };
        let share = slot.usage.share(now);
        if share < least.1 {
            least = (way, share);
        }
    }
    least.0
}
