//! Per-account login lockout, held in this process.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const MAX_FAILURES: u32 = 10;
const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_TRACKED: usize = 10_000;

struct Entry {
    failures: u32,
    /// End of the counting window, or of the lock once `failures` reaches the limit.
    expires: Instant,
}

/// Counts failed logins per account name, whether or not the account exists (a lockout only for
/// real accounts would reveal which ones are real).
pub(crate) struct Lockout {
    entries: Mutex<HashMap<String, Entry>>,
    capacity: usize,
}

impl Lockout {
    pub(crate) fn new() -> Self {
        Self::with_capacity(MAX_TRACKED)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            capacity,
        }
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Time left on the account's lock, if it is locked.
    pub(crate) fn locked_for(&self, account: &str, now: Instant) -> Option<Duration> {
        self.entries()
            .get(account)
            .filter(|e| e.failures >= MAX_FAILURES && e.expires > now)
            .map(|e| e.expires - now)
    }

    /// Records a failed login; true when this failure locks the account.
    pub(crate) fn record_failure(&self, account: &str, now: Instant) -> bool {
        let mut entries = self.entries();
        if !entries.contains_key(account) && entries.len() >= self.capacity {
            entries.retain(|_, e| e.expires > now);
            if entries.len() >= self.capacity {
                // Drop the entry closest to harmless, so that a flood of made-up names
                // displaces itself rather than an account that is under attack.
                let victim = entries
                    .iter()
                    .min_by_key(|(_, e)| (e.failures, e.expires))
                    .map(|(name, _)| name.clone());
                if let Some(name) = victim {
                    entries.remove(&name);
                }
            }
        }
        let entry = entries.entry(account.to_string()).or_insert(Entry {
            failures: 0,
            expires: now + WINDOW,
        });
        if entry.expires <= now {
            entry.failures = 0;
            entry.expires = now + WINDOW;
        }
        if entry.failures >= MAX_FAILURES {
            return false; // already locked by a concurrent attempt
        }
        entry.failures += 1;
        if entry.failures == MAX_FAILURES {
            entry.expires = now + WINDOW;
            return true;
        }
        false
    }

    pub(crate) fn reset(&self, account: &str) {
        self.entries().remove(account);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_on_the_tenth_failure_and_unlocks_after_the_window() {
        let lockout = Lockout::new();
        let t0 = Instant::now();
        for _ in 0..9 {
            assert!(!lockout.record_failure("a", t0));
        }
        assert_eq!(lockout.locked_for("a", t0), None);
        let t1 = t0 + Duration::from_secs(60);
        assert!(lockout.record_failure("a", t1));
        assert_eq!(lockout.locked_for("a", t1), Some(WINDOW));
        assert_eq!(lockout.locked_for("b", t1), None);
        assert_eq!(lockout.locked_for("a", t1 + WINDOW), None);
        assert!(!lockout.record_failure("a", t1 + WINDOW));
        assert_eq!(lockout.locked_for("a", t1 + WINDOW), None);
    }

    #[test]
    fn success_and_an_expired_window_restart_the_count() {
        let lockout = Lockout::new();
        let t0 = Instant::now();
        for _ in 0..9 {
            lockout.record_failure("a", t0);
            lockout.record_failure("b", t0);
        }
        lockout.reset("a");
        assert!(!lockout.record_failure("a", t0));
        assert!(!lockout.record_failure("b", t0 + WINDOW));
    }

    #[test]
    fn a_flood_of_names_stays_bounded_and_does_not_free_a_locked_account() {
        let lockout = Lockout::with_capacity(8);
        let t0 = Instant::now();
        for _ in 0..10 {
            lockout.record_failure("target", t0);
        }
        for i in 0..100 {
            lockout.record_failure(&format!("noise{i}"), t0);
        }
        assert!(lockout.locked_for("target", t0).is_some());
        assert_eq!(lockout.entries().len(), 8);
    }
}
