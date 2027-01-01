//! Password policy and argon2id hashing.

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use rand::RngCore;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Semaphore;

pub const MIN_PASSWORD_CHARS: usize = 12;
pub const MAX_PASSWORD_CHARS: usize = 128;

/// Each argon2id run holds 19 MiB; without a cap a login flood would use all of tokio's
/// blocking threads at once.
static HASH_PERMITS: Semaphore = Semaphore::const_new(4);

pub(crate) fn check_policy(password: &str) -> Result<(), String> {
    if (MIN_PASSWORD_CHARS..=MAX_PASSWORD_CHARS).contains(&password.chars().count()) {
        Ok(())
    } else {
        Err(format!(
            "Password must be {MIN_PASSWORD_CHARS} to {MAX_PASSWORD_CHARS} characters"
        ))
    }
}

/// Hashes to an argon2id PHC string. CPU-bound: use `hash` from async code.
pub(crate) fn hash_blocking(password: &str) -> Result<String, String> {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let salt = SaltString::encode_b64(&salt).map_err(|e| format!("salt: {e}"))?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| format!("argon2: {e}"))
}

/// Compared against when there is no usable stored hash, so that an unknown account costs the
/// same time as a wrong password.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| hash_blocking("no account has this password").expect("argon2 defaults"))
}

/// Computes the dummy hash ahead of the first login, which would otherwise pay for it.
pub(crate) fn warm_up() {
    dummy_hash();
}

fn verify_blocking(password: &str, stored: Option<&str>) -> bool {
    let matches = |hash: &PasswordHash<'_>| {
        Argon2::default()
            .verify_password(password.as_bytes(), hash)
            .is_ok()
    };
    match stored.and_then(|s| PasswordHash::new(s).ok()) {
        Some(hash) => matches(&hash),
        None => {
            if let Ok(hash) = PasswordHash::new(dummy_hash()) {
                std::hint::black_box(matches(&hash));
            }
            false
        }
    }
}

pub(crate) async fn hash(password: &str) -> Result<String, String> {
    let password = password.to_string();
    run(move || hash_blocking(&password)).await?
}

/// `stored` is `None` for an unknown account. Anything that is not a PHC string never matches.
pub(crate) async fn verify(password: &str, stored: Option<String>) -> Result<bool, String> {
    let password = password.to_string();
    run(move || verify_blocking(&password, stored.as_deref())).await
}

/// Longest a login or signup waits for a hashing permit. Past this the caller is told to retry,
/// instead of queueing behind a flood with no bound.
const HASH_WAIT: Duration = Duration::from_secs(2);

async fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let permit = match tokio::time::timeout(HASH_WAIT, HASH_PERMITS.acquire()).await {
        Ok(permit) => permit.map_err(|e| format!("password worker: {e}"))?,
        Err(_) => return Err("unavailable: password hashing is busy".into()),
    };
    tokio::task::spawn_blocking(move || {
        // Held by the work itself, not by the request, which may be cancelled first.
        let _permit = permit;
        f()
    })
    .await
    .map_err(|e| format!("password worker: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_salted_argon2id_and_verify_only_the_right_password() {
        let a = hash_blocking("correct horse battery").unwrap();
        let b = hash_blocking("correct horse battery").unwrap();
        assert!(a.starts_with("$argon2id$"));
        assert_ne!(a, b);
        assert!(verify_blocking("correct horse battery", Some(&a)));
        assert!(!verify_blocking("correct horse batterz", Some(&a)));
    }

    #[test]
    fn stored_plaintext_and_unknown_accounts_never_match() {
        assert!(!verify_blocking("password123", Some("password123")));
        assert!(!verify_blocking("", Some("")));
        assert!(!verify_blocking("no account has this password", None));
    }

    #[test]
    fn policy_counts_characters_from_12_to_128() {
        assert!(check_policy(&"a".repeat(11)).is_err());
        assert!(check_policy(&"é".repeat(12)).is_ok());
        assert!(check_policy(&"a".repeat(128)).is_ok());
        assert!(check_policy(&"a".repeat(129)).is_err());
    }
}
