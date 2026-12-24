//! Authentication settings read once at startup.

use crate::config::{parse_bool, Environment};
use std::time::Duration;

const DEFAULT_TOKEN_TTL_SECS: u64 = 3600;
const TOKEN_TTL_RANGE_SECS: std::ops::RangeInclusive<u64> = 60..=86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthSettings {
    /// `AUTH_ALLOW_SIGNUP`: self-registration of `viewer` accounts.
    pub allow_signup: bool,
    /// `MTLS_TRUSTED_CERT_HEADER`: believe the client-certificate header. Only safe behind a
    /// proxy that terminates mTLS and overwrites the header on every request.
    pub trust_client_cert_header: bool,
    /// `ACCESS_TOKEN_TTL_SECS`: lifetime of every access token the API issues.
    pub access_token_ttl: Duration,
}

impl AuthSettings {
    pub fn from_env(environment: Environment) -> Result<Self, String> {
        Self::from_lookup(environment, |k| std::env::var(k).ok())
    }

    pub fn from_lookup(
        environment: Environment,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let flag = |key: &str, default: bool| parse_bool(key, lookup(key).as_deref(), default);

        let ttl = match lookup("ACCESS_TOKEN_TTL_SECS") {
            Some(v) if !v.trim().is_empty() => v
                .trim()
                .parse()
                .ok()
                .filter(|secs| TOKEN_TTL_RANGE_SECS.contains(secs))
                .ok_or_else(|| {
                    format!(
                        "ACCESS_TOKEN_TTL_SECS={v:?}: expected whole seconds from {} to {}",
                        TOKEN_TTL_RANGE_SECS.start(),
                        TOKEN_TTL_RANGE_SECS.end()
                    )
                })?,
            _ => DEFAULT_TOKEN_TTL_SECS,
        };

        Ok(Self {
            allow_signup: flag("AUTH_ALLOW_SIGNUP", !environment.is_production())?,
            trust_client_cert_header: flag("MTLS_TRUSTED_CERT_HEADER", false)?,
            access_token_ttl: Duration::from_secs(ttl),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Environment::{Development, Production};

    fn with(environment: Environment, key: &str, value: &str) -> Result<AuthSettings, String> {
        AuthSettings::from_lookup(environment, |k| (k == key).then(|| value.to_string()))
    }

    #[test]
    fn defaults_are_closed_in_production() {
        let production = AuthSettings::from_lookup(Production, |_| None).unwrap();
        assert!(!production.allow_signup);
        assert!(!production.trust_client_cert_header);
        assert_eq!(production.access_token_ttl, Duration::from_secs(3600));

        let development = AuthSettings::from_lookup(Development, |_| None).unwrap();
        assert!(development.allow_signup);
        assert!(!development.trust_client_cert_header);
    }

    #[test]
    fn invalid_values_are_errors() {
        for (key, value) in [
            ("AUTH_ALLOW_SIGNUP", "maybe"),
            ("MTLS_TRUSTED_CERT_HEADER", "enabled"),
            ("ACCESS_TOKEN_TTL_SECS", "59"),
            ("ACCESS_TOKEN_TTL_SECS", "86401"),
            ("ACCESS_TOKEN_TTL_SECS", "1h"),
            ("ACCESS_TOKEN_TTL_SECS", "-60"),
        ] {
            assert!(with(Production, key, value).is_err(), "{key}={value}");
        }
        assert!(
            with(Production, "AUTH_ALLOW_SIGNUP", "true")
                .unwrap()
                .allow_signup
        );
        assert_eq!(
            with(Production, "ACCESS_TOKEN_TTL_SECS", "60")
                .unwrap()
                .access_token_ttl,
            Duration::from_secs(60)
        );
    }
}
