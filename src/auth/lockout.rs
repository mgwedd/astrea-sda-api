//! Login lockout, held in this process.
//!
//! Failures are counted for the pair (account, client address). Ten failures from one address
//! refuse that address. Thirty failures against one account, from any addresses, slow every
//! later attempt instead of refusing a correct password from somewhere else. A second API
//! process keeps its own counts.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const PAIR_LIMIT: u32 = 10;
/// Above this, attempts are delayed. The account is not refused outright.
const ACCOUNT_SLOW_AT: u32 = 30;
const SLOWDOWN: Duration = Duration::from_secs(2);
const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_TRACKED: usize = 10_000;

struct Entry {
    failures: u32,
    /// End of the counting window, or of the lock once `failures` reaches the limit.
    expires: Instant,
}

/// Counts failed logins, whether or not the account exists (a lockout only for real accounts
/// would reveal which ones are real).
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

    /// Time left on this client address's refusal, if it is refused.
    pub(crate) fn refusal(&self, account: &str, client: &str, now: Instant) -> Option<Duration> {
        self.entries()
            .get(&pair_key(account, client))
            .filter(|e| e.failures >= PAIR_LIMIT && e.expires > now)
            .map(|e| e.expires - now)
    }

    /// Delay to apply before checking the password, once the account has been guessed at from
    /// many addresses. `None` when the account is not in that state.
    pub(crate) fn slowdown(&self, account: &str, now: Instant) -> Option<Duration> {
        self.entries()
            .get(&account_key(account))
            .filter(|e| e.failures >= ACCOUNT_SLOW_AT && e.expires > now)
            .map(|_| SLOWDOWN)
    }

    /// Records a failed login. True when this failure starts refusing `client`.
    pub(crate) fn record_failure(&self, account: &str, client: &str, now: Instant) -> bool {
        self.bump(&account_key(account), now, u32::MAX);
        let pair = self.bump(&pair_key(account, client), now, PAIR_LIMIT);
        pair == PAIR_LIMIT
    }

    /// Returns the failure count after this attempt. `limit` stops the count, so a refused
    /// address does not grow without bound.
    fn bump(&self, key: &str, now: Instant, limit: u32) -> u32 {
        let mut entries = self.entries();
        if !entries.contains_key(key) && entries.len() >= self.capacity {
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
        let entry = entries.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            expires: now + WINDOW,
        });
        if entry.expires <= now {
            entry.failures = 0;
            entry.expires = now + WINDOW;
        }
        if entry.failures < limit {
            entry.failures += 1;
            if entry.failures == limit || entry.failures == ACCOUNT_SLOW_AT {
                entry.expires = now + WINDOW;
            }
        }
        entry.failures
    }

    /// Forgets this address's failures and the account-wide count. Other addresses stay refused.
    pub(crate) fn reset(&self, account: &str, client: &str) {
        let mut entries = self.entries();
        entries.remove(&pair_key(account, client));
        entries.remove(&account_key(account));
    }
}

fn pair_key(account: &str, client: &str) -> String {
    format!("p\n{account}\n{client}")
}

fn account_key(account: &str) -> String {
    format!("a\n{account}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_is_refused_on_the_tenth_failure_and_another_is_not() {
        let lockout = Lockout::new();
        let t0 = Instant::now();
        for _ in 0..9 {
            assert!(!lockout.record_failure("a", "1.1.1.1", t0));
        }
        assert_eq!(lockout.refusal("a", "1.1.1.1", t0), None);
        let t1 = t0 + Duration::from_secs(60);
        assert!(lockout.record_failure("a", "1.1.1.1", t1));
        assert_eq!(lockout.refusal("a", "1.1.1.1", t1), Some(WINDOW));
        assert_eq!(lockout.refusal("a", "2.2.2.2", t1), None);
        assert_eq!(lockout.refusal("b", "1.1.1.1", t1), None);
        assert_eq!(lockout.slowdown("a", t1), None);
        assert_eq!(lockout.refusal("a", "1.1.1.1", t1 + WINDOW), None);
        assert!(!lockout.record_failure("a", "1.1.1.1", t1 + WINDOW));
    }

    #[test]
    fn many_addresses_slow_the_account_without_refusing_a_new_one() {
        let lockout = Lockout::new();
        let t0 = Instant::now();
        for i in 0..ACCOUNT_SLOW_AT {
            assert!(lockout.slowdown("a", t0).is_none(), "{i}");
            lockout.record_failure("a", &format!("10.0.0.{i}"), t0);
        }
        assert_eq!(lockout.slowdown("a", t0), Some(SLOWDOWN));
        assert_eq!(lockout.refusal("a", "10.9.9.9", t0), None);
    }

    #[test]
    fn success_clears_that_address_and_the_account_but_not_another_address() {
        let lockout = Lockout::new();
        let t0 = Instant::now();
        for _ in 0..PAIR_LIMIT {
            lockout.record_failure("a", "1.1.1.1", t0);
            lockout.record_failure("a", "2.2.2.2", t0);
        }
        lockout.reset("a", "1.1.1.1");
        assert_eq!(lockout.refusal("a", "1.1.1.1", t0), None);
        assert_eq!(lockout.slowdown("a", t0), None);
        assert!(lockout.refusal("a", "2.2.2.2", t0).is_some());
        assert!(!lockout.record_failure("b", "9.9.9.9", t0 + WINDOW));
    }

    #[test]
    fn a_flood_of_names_stays_bounded_and_does_not_free_a_refused_address() {
        let lockout = Lockout::with_capacity(8);
        let t0 = Instant::now();
        for _ in 0..PAIR_LIMIT {
            lockout.record_failure("target", "1.1.1.1", t0);
        }
        for i in 0..100 {
            lockout.record_failure(&format!("noise{i}"), "9.9.9.9", t0);
        }
        assert!(lockout.refusal("target", "1.1.1.1", t0).is_some());
        assert!(lockout.entries().len() <= 8);
    }
}
