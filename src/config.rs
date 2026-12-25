use crate::auth::UserRole;
use std::collections::HashMap;
use std::env;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

/// Deployment mode. Unset means `Production`: anything that weakens security or durability
/// (in-memory storage, seeded accounts, ephemeral signing keys, open signup) has to be asked
/// for by name with `ASTREA_ENV=development`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Environment {
    Production,
    Development,
}

impl Environment {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("production") | Some("prod") => Ok(Self::Production),
            Some("development") | Some("dev") | Some("test") => Ok(Self::Development),
            Some(other) => Err(format!(
                "ASTREA_ENV={other:?}: expected \"production\" or \"development\""
            )),
        }
    }

    pub fn from_env() -> Result<Self, String> {
        Self::parse(env::var("ASTREA_ENV").ok().as_deref())
    }

    pub fn is_production(self) -> bool {
        self == Self::Production
    }
}

/// Which browser origins may call the API cross-origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CorsPolicy {
    /// No CORS headers: only same-origin pages (the bundled viewer and docs) can call the API.
    SameOrigin,
    /// Any origin (`CORS_ALLOWED_ORIGINS=*`).
    Any,
    /// Exact origins, e.g. `https://ops.example.mil`.
    Origins(Vec<String>),
}

impl CorsPolicy {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        let entries: Vec<&str> = value
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .collect();
        if entries.is_empty() {
            return Ok(Self::SameOrigin);
        }
        if entries == ["*"] {
            return Ok(Self::Any);
        }
        for origin in &entries {
            let rest = origin
                .strip_prefix("https://")
                .or_else(|| origin.strip_prefix("http://"))
                .ok_or_else(|| {
                    format!("CORS_ALLOWED_ORIGINS entry {origin:?}: expected scheme://host[:port]")
                })?;
            if rest.is_empty() || rest.contains('/') || rest.contains('*') {
                return Err(format!(
                    "CORS_ALLOWED_ORIGINS entry {origin:?}: expected scheme://host[:port] with no path or wildcard"
                ));
            }
        }
        Ok(Self::Origins(
            entries.into_iter().map(str::to_string).collect(),
        ))
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub environment: Environment,
    pub host: IpAddr,
    pub port: u16,
    pub express_cores: usize,
    pub heavy_cores: usize,
    /// Concurrent compute jobs a single user may have in flight, by role.
    pub compute_job_quota: RoleQuota,
    pub redis_url: Option<String>,
    pub cors: CorsPolicy,
    /// Upper bound on how long any one request may run before the server answers 504.
    pub request_timeout: Duration,
    /// Largest request body accepted, in bytes.
    pub max_body_bytes: usize,
    /// How long in-flight requests get to finish after SIGTERM/SIGINT.
    pub shutdown_grace: Duration,
}

/// Used when `COMPUTE_JOB_QUOTA_BY_ROLE` is unset.
const DEFAULT_COMPUTE_JOB_QUOTA: &str = "default=5,admin=50";

/// Positive per-role limits; roles not listed get the `default` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct RoleQuota {
    by_role: HashMap<String, usize>,
    default: usize,
}

impl RoleQuota {
    /// Parses `role=limit` pairs, e.g. `default=5,editor=10,admin=50`. A missing `default`
    /// is 5. Anything malformed (no `=`, unknown role, non-positive or non-numeric limit) is
    /// an error: a misconfigured quota must stop startup, not silently change limits.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut by_role = HashMap::new();
        for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (role, n) = entry
                .split_once('=')
                .ok_or_else(|| format!("{entry:?}: expected role=limit"))?;
            let role = role.trim().to_ascii_lowercase();
            let n: usize = n
                .trim()
                .parse()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| format!("{entry:?}: needs a positive integer limit"))?;
            if role != "default" && UserRole::from_name(&role).is_none() {
                return Err(format!("{entry:?}: no such role"));
            }
            by_role.insert(role, n);
        }
        let default = by_role.remove("default").unwrap_or(5);
        Ok(Self { by_role, default })
    }

    pub fn for_role(&self, role: &str) -> usize {
        self.by_role
            .get(&role.to_ascii_lowercase())
            .copied()
            .unwrap_or(self.default)
    }
}

pub type Config = ServerConfig;

/// URL and anon key of the Supabase project, if one is configured. Half of the pair is an error:
/// ignoring it would silently run on other storage than intended.
pub fn supabase_pair(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<(String, String)>, String> {
    let set = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());
    match (set("SUPABASE_URL"), set("SUPABASE_ANON_KEY")) {
        (Some(url), Some(key)) => Ok(Some((url, key))),
        (None, None) => Ok(None),
        (Some(_), None) => Err("SUPABASE_URL is set without SUPABASE_ANON_KEY".into()),
        (None, Some(_)) => Err("SUPABASE_ANON_KEY is set without SUPABASE_URL".into()),
    }
}

/// A set-but-unparsable value is an error rather than a silent default: `PORT=80800` must
/// stop startup, not quietly listen somewhere else.
fn parsed<T: FromStr>(
    lookup: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: T,
) -> Result<T, String> {
    match lookup(key).map(|v| v.trim().to_string()) {
        None => Ok(default),
        Some(v) if v.is_empty() => Ok(default),
        Some(v) => v.parse().map_err(|_| format!("{key}={v:?} is not valid")),
    }
}

fn positive<T: FromStr + PartialOrd + Default>(
    lookup: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: T,
) -> Result<T, String> {
    let value = parsed(lookup, key, default)?;
    if value > T::default() {
        Ok(value)
    } else {
        Err(format!("{key} must be greater than 0"))
    }
}

/// `true`/`1`/`yes`/`on` and `false`/`0`/`no`/`off`, case-insensitive; anything else is an error.
pub fn parse_bool(key: &str, value: Option<&str>, default: bool) -> Result<bool, String> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") => Ok(default),
        Some("true" | "1" | "yes" | "on") => Ok(true),
        Some("false" | "0" | "no" | "off") => Ok(false),
        Some(other) => Err(format!("{key}={other:?}: expected true or false")),
    }
}

/// Reads a boolean environment variable, failing on values that are neither true nor false.
pub fn env_bool(key: &str, default: bool) -> Result<bool, String> {
    parse_bool(key, env::var(key).ok().as_deref(), default)
}

impl ServerConfig {
    /// Reads and validates the process environment.
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| env::var(k).ok())
    }

    /// Same as `from_env`, over any key lookup, so tests never touch the process environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        Ok(Self {
            environment: Environment::parse(lookup("ASTREA_ENV").as_deref())?,
            host: parsed(&lookup, "HOST", IpAddr::from([0, 0, 0, 0]))?,
            port: positive(&lookup, "PORT", 8080u16)?,
            express_cores: positive(&lookup, "MAX_EXPRESS_CORES", 3usize)?,
            heavy_cores: positive(&lookup, "MAX_HEAVY_CORES", 1usize)?,
            compute_job_quota: RoleQuota::parse(
                &lookup("COMPUTE_JOB_QUOTA_BY_ROLE")
                    .unwrap_or_else(|| DEFAULT_COMPUTE_JOB_QUOTA.to_string()),
            )
            .map_err(|e| format!("invalid COMPUTE_JOB_QUOTA_BY_ROLE: {e}"))?,
            redis_url: lookup("REDIS_URL").filter(|u| !u.trim().is_empty()),
            cors: CorsPolicy::parse(lookup("CORS_ALLOWED_ORIGINS").as_deref())?,
            request_timeout: Duration::from_secs(positive(&lookup, "REQUEST_TIMEOUT_SECS", 60u64)?),
            max_body_bytes: positive(&lookup, "MAX_REQUEST_BODY_BYTES", 1_048_576usize)?,
            shutdown_grace: Duration::from_secs(positive(&lookup, "SHUTDOWN_GRACE_SECS", 25u64)?),
        })
    }

    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }
}

/// `scheme://host:port/db` with any `user:password@` removed, for log lines.
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<redacted>".to_string();
    };
    // The last '@' of the whole URL, as passwords can contain any character unescaped.
    let rest = rest.rsplit_once('@').map_or(rest, |(_, rest)| rest);
    let host_and_path = rest.split('?').next().unwrap_or("");
    format!("{scheme}://{host_and_path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(pairs: &[(&str, &str)]) -> Result<ServerConfig, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ServerConfig::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn defaults_are_production_on_8080_with_same_origin_cors() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.environment, Environment::Production);
        assert_eq!(c.socket_addr().to_string(), "0.0.0.0:8080");
        assert_eq!(c.cors, CorsPolicy::SameOrigin);
        assert_eq!(c.redis_url, None);
    }

    #[test]
    fn set_but_invalid_values_stop_startup() {
        for (key, value) in [
            ("PORT", "80800"),
            ("PORT", "0"),
            ("PORT", "http"),
            ("HOST", "not-an-ip"),
            ("MAX_EXPRESS_CORES", "0"),
            ("MAX_HEAVY_CORES", "-1"),
            ("ASTREA_ENV", "staging"),
            ("REQUEST_TIMEOUT_SECS", "0"),
            ("CORS_ALLOWED_ORIGINS", "example.com"),
            ("CORS_ALLOWED_ORIGINS", "https://*.example.com"),
            ("CORS_ALLOWED_ORIGINS", "https://a.example/path"),
            ("COMPUTE_JOB_QUOTA_BY_ROLE", "admin=0"),
            ("COMPUTE_JOB_QUOTA_BY_ROLE", "admn=50"),
        ] {
            assert!(cfg(&[(key, value)]).is_err(), "{key}={value} was accepted");
        }
    }

    #[test]
    fn ipv6_host_and_explicit_cors_origins_parse() {
        let c = cfg(&[
            ("HOST", "::"),
            ("PORT", "9443"),
            ("ASTREA_ENV", "Development"),
            (
                "CORS_ALLOWED_ORIGINS",
                "https://ops.example.mil, http://localhost:5173",
            ),
        ])
        .unwrap();
        assert_eq!(c.socket_addr().to_string(), "[::]:9443");
        assert_eq!(c.environment, Environment::Development);
        assert_eq!(
            c.cors,
            CorsPolicy::Origins(vec![
                "https://ops.example.mil".into(),
                "http://localhost:5173".into()
            ])
        );
        assert_eq!(
            cfg(&[("CORS_ALLOWED_ORIGINS", "*")]).unwrap().cors,
            CorsPolicy::Any
        );
    }

    #[test]
    fn booleans_reject_anything_but_true_or_false() {
        assert_eq!(parse_bool("K", Some("TRUE"), false), Ok(true));
        assert_eq!(parse_bool("K", Some("off"), true), Ok(false));
        assert_eq!(parse_bool("K", None, true), Ok(true));
        assert!(parse_bool("K", Some("enabled"), false).is_err());
    }

    #[test]
    fn redacted_urls_keep_host_and_drop_credentials_and_query() {
        assert_eq!(
            redact_url("rediss://default:s3cret@cache.example:6380/0?x=tok"),
            "rediss://cache.example:6380/0"
        );
        assert_eq!(
            redact_url("postgres://astrea:p%40ss@db:5432/astrea_sda"),
            "postgres://db:5432/astrea_sda"
        );
        assert_eq!(
            redact_url("redis://127.0.0.1:6379"),
            "redis://127.0.0.1:6379"
        );
        assert_eq!(redact_url("garbage"), "<redacted>");
        // Unescaped separators in the password.
        assert_eq!(
            redact_url("redis://default:s3/cr?e@t@cache:6379/0"),
            "redis://cache:6379/0"
        );
    }
}
