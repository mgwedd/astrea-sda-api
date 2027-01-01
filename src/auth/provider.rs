//! Account stores. A provider only registers accounts and checks credentials; tokens, signup
//! policy, lockout and auditing are the handlers' job and identical for every provider.

use crate::auth::claims::UserRole;
use crate::auth::password;
use crate::config::{redact_url, Environment};
use axum::async_trait;
use serde::Deserialize;
use sqlx::Row;
use std::collections::HashMap;
use std::sync::{OnceLock, PoisonError, RwLock};
use std::time::Duration;

/// An authenticated account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// Becomes the token's `sub`.
    pub subject: String,
    pub role: UserRole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    Created(Account),
    /// The account exists only once its email address has been confirmed.
    PendingConfirmation,
    /// The store answered and refused, e.g. because the address is taken. Holds the reason.
    Rejected(String),
}

/// An error means the store could not answer, so the caller may try again. Errors are details for
/// the log; callers of the API get a generic message.
#[async_trait]
pub trait AuthProvider: Send + Sync {
    /// Creates a `viewer` account. `email` is normalised and `password` meets the policy.
    async fn register(&self, email: &str, password: &str) -> Result<Registration, String>;

    /// `None` when the account does not exist or the password is wrong.
    async fn authenticate(&self, email: &str, password: &str) -> Result<Option<Account>, String>;

    /// Proves the account store answers. The default suits a store that lives in this process.
    async fn ping(&self) -> Result<(), String> {
        Ok(())
    }

    /// Pool that holds `used_assertions`, when this store is that database.
    fn assertion_pool(&self) -> Option<sqlx::PgPool> {
        None
    }
}

const SEED_PASSWORD: &str = "password123";
const SEED_ACCOUNTS: [(&str, UserRole); 3] = [
    ("admin@astrea.local", UserRole::Admin),
    ("editor@astrea.local", UserRole::Editor),
    ("viewer@astrea.local", UserRole::Viewer),
];

/// Development-only accounts in memory, seeded with well-known credentials.
pub struct MemoryAuthProvider {
    users: RwLock<HashMap<String, (String, UserRole)>>, // email -> (PHC hash, role)
}

impl MemoryAuthProvider {
    pub fn new(environment: Environment) -> Result<Self, String> {
        if environment.is_production() {
            return Err("in-memory accounts are only available with ASTREA_ENV=development".into());
        }
        static SEED_HASH: OnceLock<String> = OnceLock::new();
        let hash = SEED_HASH
            .get_or_init(|| password::hash_blocking(SEED_PASSWORD).expect("argon2 defaults"));
        Ok(Self {
            users: RwLock::new(
                SEED_ACCOUNTS
                    .iter()
                    .map(|(email, role)| (email.to_string(), (hash.clone(), *role)))
                    .collect(),
            ),
        })
    }
}

#[async_trait]
impl AuthProvider for MemoryAuthProvider {
    async fn register(&self, email: &str, password: &str) -> Result<Registration, String> {
        let hash = password::hash(password).await?;
        let mut users = self.users.write().unwrap_or_else(PoisonError::into_inner);
        if users.contains_key(email) {
            return Ok(Registration::Rejected("email already registered".into()));
        }
        users.insert(email.to_string(), (hash, UserRole::Viewer));
        Ok(Registration::Created(Account {
            subject: email.to_string(),
            role: UserRole::Viewer,
        }))
    }

    async fn authenticate(&self, email: &str, password: &str) -> Result<Option<Account>, String> {
        let (hash, role) = {
            let users = self.users.read().unwrap_or_else(PoisonError::into_inner);
            users.get(email).cloned().unzip()
        };
        let matches = password::verify(password, hash).await?;
        Ok(role.filter(|_| matches).map(|role| Account {
            subject: email.to_string(),
            role,
        }))
    }
}

/// Checks credentials against Supabase GoTrue. Its tokens are discarded: the API issues its own.
pub struct SupabaseAuthProvider {
    base_url: String,
    anon_key: String,
    client: reqwest::Client,
}

/// The GoTrue user fields used here. `user_metadata` is deliberately absent: users can edit it.
#[derive(Deserialize)]
struct SupabaseUser {
    id: String,
    #[serde(default)]
    app_metadata: SupabaseAppMetadata,
}

#[derive(Default, Deserialize)]
struct SupabaseAppMetadata {
    #[serde(default)]
    role: Option<String>,
}

#[derive(Deserialize)]
struct SupabaseSession {
    user: SupabaseUser,
}

impl SupabaseUser {
    fn into_account(self) -> Account {
        Account {
            subject: self.id,
            role: self
                .app_metadata
                .role
                .as_deref()
                .and_then(UserRole::from_name)
                .unwrap_or(UserRole::Viewer),
        }
    }
}

impl SupabaseAuthProvider {
    pub fn new(environment: Environment, url: &str, anon_key: &str) -> Result<Self, String> {
        let base_url = url.trim().trim_end_matches('/').to_string();
        let allowed = base_url.starts_with("https://")
            || (!environment.is_production() && base_url.starts_with("http://"));
        if !allowed {
            return Err("SUPABASE_URL must start with https://: passwords are sent to it".into());
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("Supabase HTTP client: {e}"))?;
        Ok(Self {
            base_url,
            anon_key: anon_key.trim().to_string(),
            client,
        })
    }

    async fn post(
        &self,
        path: &str,
        email: &str,
        password: &str,
    ) -> Result<reqwest::Response, String> {
        self.client
            .post(format!("{}/auth/v1/{path}", self.base_url))
            .header("apikey", &self.anon_key)
            .json(&serde_json::json!({"email": email, "password": password}))
            .send()
            .await
            .map_err(|e| format!("Supabase request failed: {}", e.without_url()))
    }
}

#[async_trait]
impl AuthProvider for SupabaseAuthProvider {
    async fn register(&self, email: &str, password: &str) -> Result<Registration, String> {
        let response = self.post("signup", email, password).await?;
        let status = response.status();
        if !status.is_success() {
            // GoTrue's `error_code` is a fixed identifier such as `weak_password`.
            let body: serde_json::Value = response.json().await.unwrap_or_default();
            let code = body["error_code"].as_str().unwrap_or("no error code");
            let detail = format!("Supabase signup returned {status}: {code}");
            // Anything else is an outage, a rate limit or a rejected API key.
            return if matches!(status.as_u16(), 400 | 409 | 422) {
                Ok(Registration::Rejected(detail))
            } else {
                Err(detail)
            };
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("invalid Supabase signup response: {e}"))?;
        // A session means the account is usable now; a bare user means its email address has to
        // be confirmed first.
        if body.get("access_token").is_none_or(|t| t.is_null()) {
            return Ok(Registration::PendingConfirmation);
        }
        serde_json::from_value::<SupabaseSession>(body)
            .map(|session| Registration::Created(session.user.into_account()))
            .map_err(|_| "Supabase signup response has no usable user".into())
    }

    async fn authenticate(&self, email: &str, password: &str) -> Result<Option<Account>, String> {
        let response = self
            .post("token?grant_type=password", email, password)
            .await?;
        let status = response.status();
        if status.as_u16() == 200 {
            return response
                .json::<SupabaseSession>()
                .await
                .map(|session| Some(session.user.into_account()))
                .map_err(|e| format!("invalid Supabase login response: {e}"));
        }
        // A wrong password is `invalid_grant` (400, sometimes 401). A rejected API key is 401
        // or 403 without that code, and must not be counted as a failed password.
        let body: serde_json::Value = response.json().await.unwrap_or_default();
        let code = body["error_code"].as_str().unwrap_or("");
        let wrong_password = matches!(status.as_u16(), 400 | 422)
            || (status.as_u16() == 401 && matches!(code, "invalid_grant" | "invalid_credentials"));
        if wrong_password {
            Ok(None)
        } else {
            Err(format!("Supabase login returned {status}"))
        }
    }

    async fn ping(&self) -> Result<(), String> {
        let response = self
            .client
            .get(format!("{}/auth/v1/health", self.base_url))
            .header("apikey", &self.anon_key)
            .send()
            .await
            .map_err(|e| format!("Supabase health failed: {}", e.without_url()))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("Supabase health returned {}", response.status()))
        }
    }
}

/// The administrator named by `BOOTSTRAP_ADMIN_EMAIL` and `BOOTSTRAP_ADMIN_PASSWORD`.
pub(crate) struct BootstrapAdmin {
    email: String,
    password: String,
}

impl BootstrapAdmin {
    pub(crate) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let email = lookup("BOOTSTRAP_ADMIN_EMAIL").filter(|v| !v.trim().is_empty());
        let password = lookup("BOOTSTRAP_ADMIN_PASSWORD").filter(|v| !v.is_empty());
        match (email, password) {
            (None, None) => Ok(None),
            (Some(email), Some(password)) => {
                let email =
                    normalize_email(&email).ok_or("BOOTSTRAP_ADMIN_EMAIL is not an email")?;
                password::check_policy(&password)
                    .map_err(|e| format!("BOOTSTRAP_ADMIN_PASSWORD: {e}"))?;
                Ok(Some(Self { email, password }))
            }
            _ => Err(
                "set both BOOTSTRAP_ADMIN_EMAIL and BOOTSTRAP_ADMIN_PASSWORD, or neither".into(),
            ),
        }
    }
}

/// Trimmed and lowercased, or `None` if it cannot be an email address.
pub(crate) fn normalize_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let valid = !local.is_empty()
        && !domain.is_empty()
        && email.len() <= 254
        && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    valid.then_some(email)
}

/// Accounts in the PostgreSQL `users` table, with argon2id password hashes.
pub struct PostgresAuthProvider {
    pool: sqlx::PgPool,
}

impl PostgresAuthProvider {
    /// Connects now, checks that the `users` table is readable and applies the bootstrap
    /// administrator. The schema has to exist already.
    pub(crate) async fn connect(
        url: &str,
        bootstrap: Option<BootstrapAdmin>,
    ) -> Result<Self, String> {
        let database = redact_url(url);
        let pool = crate::repository::data_provider::connect_pool(url, 5)
            .await
            .map_err(|e| format!("cannot connect to the account database {database}: {e}"))?;
        sqlx::query("SELECT id, email, password_hash, role FROM users LIMIT 1")
            .fetch_optional(&pool)
            .await
            .map_err(|e| format!("cannot read the users table in {database}: {e}"))?;
        let provider = Self { pool };
        if let Some(admin) = bootstrap {
            provider.apply_bootstrap(&admin).await?;
        }
        Ok(provider)
    }

    /// Sets the password as well as the role: promoting an account that someone else registered
    /// under this address first would hand them administrator access.
    async fn apply_bootstrap(&self, admin: &BootstrapAdmin) -> Result<(), String> {
        let failed = |e: sqlx::Error| format!("cannot create the bootstrap administrator: {e}");
        let hash = password::hash(&admin.password).await?;
        let updated = sqlx::query(
            "UPDATE users SET password_hash = $2, role = 'admin', updated_at = NOW() \
             WHERE LOWER(email) = $1",
        )
        .bind(&admin.email)
        .bind(&hash)
        .execute(&self.pool)
        .await
        .map_err(failed)?;
        if updated.rows_affected() == 0 {
            // The conflict arm covers another replica bootstrapping at the same moment.
            sqlx::query(
                "INSERT INTO users (id, email, password_hash, role) VALUES ($1, $2, $3, 'admin') \
                 ON CONFLICT (email) DO UPDATE \
                 SET password_hash = EXCLUDED.password_hash, role = 'admin', updated_at = NOW()",
            )
            .bind(uuid::Uuid::new_v4())
            .bind(&admin.email)
            .bind(&hash)
            .execute(&self.pool)
            .await
            .map_err(failed)?;
        }
        tracing::info!(email = %admin.email, "bootstrap administrator is in place");
        Ok(())
    }
}

#[async_trait]
impl AuthProvider for PostgresAuthProvider {
    async fn register(&self, email: &str, password: &str) -> Result<Registration, String> {
        let hash = password::hash(password).await?;
        // The unique constraint is on the text as stored, so older mixed-case rows need the
        // explicit check.
        let inserted = sqlx::query(
            "INSERT INTO users (id, email, password_hash, role) \
             SELECT $1, $2, $3, 'viewer' \
             WHERE NOT EXISTS (SELECT 1 FROM users WHERE LOWER(email) = $2)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(email)
        .bind(&hash)
        .execute(&self.pool)
        .await;
        let created = match inserted {
            Ok(done) => done.rows_affected() > 0,
            // Two signups for one address at the same moment.
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => false,
            Err(e) => return Err(e.to_string()),
        };
        if !created {
            return Ok(Registration::Rejected("email already registered".into()));
        }
        Ok(Registration::Created(Account {
            subject: email.to_string(),
            role: UserRole::Viewer,
        }))
    }

    async fn authenticate(&self, email: &str, password: &str) -> Result<Option<Account>, String> {
        // Databases older than lower-case storage can hold one address in several spellings. The
        // order makes every login pick the same row.
        let row = sqlx::query(
            "SELECT email, password_hash, role FROM users WHERE LOWER(email) = $1 \
             ORDER BY (email = $1) DESC, email LIMIT 1",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let user = match row {
            Some(row) => {
                let field = |name: &str| row.try_get::<String, _>(name).map_err(|e| e.to_string());
                Some((field("email")?, field("password_hash")?, field("role")?))
            }
            None => None,
        };
        let hash = user.as_ref().map(|(_, hash, _)| hash.clone());
        if !password::verify(password, hash).await? {
            return Ok(None);
        }
        let Some((subject, _, role)) = user else {
            return Ok(None);
        };
        let role = UserRole::from_name(&role)
            .ok_or_else(|| format!("account {subject:?} has unknown role {role:?}"))?;
        Ok(Some(Account { subject, role }))
    }

    async fn ping(&self) -> Result<(), String> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|e| format!("account database: {e}"))
    }

    fn assertion_pool(&self) -> Option<sqlx::PgPool> {
        Some(self.pool.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_accounts_do_not_exist_in_production() {
        assert!(MemoryAuthProvider::new(Environment::Production).is_err());
        assert!(MemoryAuthProvider::new(Environment::Development).is_ok());
    }

    #[tokio::test]
    async fn memory_accounts_are_stored_hashed() {
        let provider = MemoryAuthProvider::new(Environment::Development).unwrap();
        provider
            .register("new@astrea.local", "a long enough one")
            .await
            .unwrap();
        for (hash, _) in provider.users.read().unwrap().values() {
            assert!(hash.starts_with("$argon2id$"));
        }
    }

    #[test]
    fn bootstrap_admin_needs_both_values_and_a_strong_password() {
        let load = |pairs: &'static [(&str, &str)]| {
            BootstrapAdmin::from_lookup(|k| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| v.to_string())
            })
        };
        const EMAIL: &str = "BOOTSTRAP_ADMIN_EMAIL";
        const PASSWORD: &str = "BOOTSTRAP_ADMIN_PASSWORD";
        assert!(load(&[]).unwrap().is_none());
        assert!(load(&[(EMAIL, "root@ops.example")]).is_err());
        assert!(load(&[(PASSWORD, "a long enough one")]).is_err());
        assert!(load(&[(EMAIL, "root@ops.example"), (PASSWORD, "short")]).is_err());
        assert!(load(&[(EMAIL, "root"), (PASSWORD, "a long enough one")]).is_err());
        let admin = load(&[
            (EMAIL, " Root@Ops.example "),
            (PASSWORD, "a long enough one"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(admin.email, "root@ops.example");
    }

    #[test]
    fn supabase_must_be_https_in_production() {
        let new = |env, url| SupabaseAuthProvider::new(env, url, "anon").is_ok();
        assert!(new(Environment::Production, "https://x.supabase.co/"));
        assert!(!new(Environment::Production, "http://x.supabase.co"));
        assert!(new(Environment::Development, "http://127.0.0.1:54321"));
    }
}
