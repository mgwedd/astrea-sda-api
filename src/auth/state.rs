//! Everything the auth routes need, assembled once at startup.

use crate::auth::clients::ClientRegistry;
use crate::auth::lockout::Lockout;
use crate::auth::provider::{
    AuthProvider, BootstrapAdmin, MemoryAuthProvider, PostgresAuthProvider, SupabaseAuthProvider,
};
use crate::auth::replay::ReplayStore;
use crate::auth::settings::AuthSettings;
use crate::auth::{handlers, keys, password};
use crate::config::{supabase_pair, Environment};
use crate::services::ratelimit::{middleware::rate_limit_layer, RateLimits};
use axum::http::{header::CACHE_CONTROL, HeaderValue};
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use axum::Router;
use std::sync::Arc;
use tower_http::set_header::SetResponseHeaderLayer;

#[derive(Clone)]
pub struct AuthState {
    pub provider: Arc<dyn AuthProvider>,
    pub settings: AuthSettings,
    pub clients: Arc<ClientRegistry>,
    pub(crate) lockout: Arc<Lockout>,
    pub(crate) replay: Arc<ReplayStore>,
}

impl AuthState {
    pub fn new(
        provider: Arc<dyn AuthProvider>,
        settings: AuthSettings,
        clients: ClientRegistry,
    ) -> Self {
        Self {
            provider,
            settings,
            clients: Arc::new(clients),
            lockout: Arc::new(Lockout::new()),
            replay: Arc::new(ReplayStore::memory()),
        }
    }

    /// Reads the process environment. Any configuration error, or a backend that cannot be
    /// reached, is returned for the binary to stop on. Run it after the database schema exists.
    pub async fn from_env(environment: Environment) -> Result<Self, String> {
        keys::init(environment)?;
        password::warm_up();
        Self::from_lookup(environment, |k| std::env::var(k).ok()).await
    }

    async fn from_lookup(
        environment: Environment,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let set = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());

        let settings = AuthSettings::from_lookup(environment, &lookup)?;
        let bootstrap = BootstrapAdmin::from_lookup(&lookup)?;
        let clients = ClientRegistry::from_lookup(&lookup)?;
        if clients.needs_certificates() && !settings.trust_client_cert_header {
            return Err(
                "M2M_CLIENTS_FILE registers a certThumbprint, which needs MTLS_TRUSTED_CERT_HEADER=true"
                    .into(),
            );
        }

        let supabase = supabase_pair(&lookup)?;
        let postgres = set("POSTGRES_URI").or_else(|| set("DATABASE_URL"));
        if bootstrap.is_some() && (supabase.is_some() || postgres.is_none()) {
            tracing::warn!("BOOTSTRAP_ADMIN_* only applies to PostgreSQL accounts; ignored");
        }

        let provider: Arc<dyn AuthProvider> = if let Some((url, key)) = supabase {
            Arc::new(SupabaseAuthProvider::new(environment, &url, &key)?)
        } else if let Some(url) = postgres {
            Arc::new(PostgresAuthProvider::connect(&url, bootstrap).await?)
        } else if environment.is_production() {
            return Err(
                "no account backend: set POSTGRES_URI (or DATABASE_URL), or \
                        SUPABASE_URL and SUPABASE_ANON_KEY"
                    .into(),
            );
        } else {
            tracing::warn!("ASTREA_ENV=development: using built-in accounts with known passwords");
            Arc::new(MemoryAuthProvider::new(environment)?)
        };

        tracing::info!(
            allow_signup = settings.allow_signup,
            trust_client_cert_header = settings.trust_client_cert_header,
            machine_clients = clients.len(),
            "authentication configured"
        );
        let mut state = Self::new(provider, settings, clients);
        // The database outlives Redis. Redis covers Supabase and development, which have no
        // `used_assertions` table this process can write. Neither means this process only.
        state.replay = Arc::new(if let Some(pool) = state.provider.assertion_pool() {
            ReplayStore::postgres(pool)
        } else if let Some(url) = set("REDIS_URL") {
            ReplayStore::redis(&url)?
        } else {
            ReplayStore::memory()
        });
        Ok(state)
    }

    /// Built-in accounts, open signup, no machine clients: for tests and local tooling. Panics
    /// unless the process runs with `ASTREA_ENV=development`.
    pub fn development() -> Self {
        let environment = Environment::from_env().expect("invalid ASTREA_ENV");
        let provider = MemoryAuthProvider::new(environment).expect("development auth");
        let settings =
            AuthSettings::from_lookup(environment, |_| None).expect("default auth settings");
        Self::new(Arc::new(provider), settings, ClientRegistry::default())
    }
}

/// `/signup`, `/login`, `/token` and `/me`, without rate limits.
pub fn router(state: AuthState) -> Router {
    router_with_limits(state, &RateLimits::disabled())
}

/// As [`router`]: the endpoints that take credentials are charged to the stricter `auth`
/// budget, `/me` to the API's. No response may be stored by any cache.
pub fn router_with_limits(state: AuthState, limits: &RateLimits) -> Router {
    Router::new()
        .route("/signup", post(handlers::signup_handler))
        .route("/login", post(handlers::login_handler))
        .route("/token", post(handlers::token_exchange_handler))
        .route_layer(from_fn_with_state(limits.auth.clone(), rate_limit_layer))
        .route(
            "/me",
            get(handlers::me_handler)
                .layer(from_fn_with_state(limits.api.clone(), rate_limit_layer)),
        )
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn error(environment: Environment, pairs: &[(&str, &str)]) -> String {
        AuthState::from_lookup(environment, |k| {
            pairs
                .iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.to_string())
        })
        .await
        .err()
        .expect("configuration was accepted")
    }

    #[tokio::test]
    async fn production_without_an_account_backend_is_an_error() {
        let e = error(Environment::Production, &[]).await;
        assert!(e.starts_with("no account backend"), "{e}");
    }

    #[tokio::test]
    async fn half_of_the_supabase_pair_is_an_error_even_with_another_backend() {
        for (set, missing) in [
            ("SUPABASE_URL", "SUPABASE_ANON_KEY"),
            ("SUPABASE_ANON_KEY", "SUPABASE_URL"),
        ] {
            for environment in [Environment::Production, Environment::Development] {
                let e = error(environment, &[(set, "https://x"), ("POSTGRES_URI", "x")]).await;
                assert_eq!(e, format!("{set} is set without {missing}"));
            }
        }
    }

    #[tokio::test]
    async fn an_unusable_database_url_is_an_error_and_is_not_echoed() {
        let e = error(
            Environment::Development,
            &[("POSTGRES_URI", "postgres://astrea:hunter2@db:notaport/x")],
        )
        .await;
        assert!(e.contains("account database"), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
    }

    #[tokio::test]
    async fn development_without_a_backend_uses_memory() {
        let state = AuthState::from_lookup(Environment::Development, |_| None).await;
        assert!(state.is_ok());
    }
}
