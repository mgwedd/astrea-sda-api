//! Authentication and authorization.
//!
//! - `state`: `AuthState`, assembled at startup, and the `/v1/auth` router.
//! - `settings`: signup, certificate-header and token-lifetime settings.
//! - `provider`: account stores (`MemoryAuthProvider`, `PostgresAuthProvider`, `SupabaseAuthProvider`).
//! - `password`, `lockout`: argon2id hashing and the per-account login lockout.
//! - `keys`, `jwt`: signing keys and RS256 access tokens.
//! - `claims`: token claims, the role and scope check, and the Axum extractor.
//! - `clients`: registered machine clients and RFC 7523 assertions.
//! - `mtls`: RFC 8705 certificate-bound tokens.
//! - `audit`: security events on the tracing target `astrea::audit`.

mod audit;
pub mod claims;
pub mod clients;
pub mod dto;
pub mod handlers;
pub mod jwt;
pub mod keys;
mod lockout;
pub mod mtls;
mod password;
pub mod provider;
pub mod settings;
pub mod state;

pub use claims::*;
pub use clients::ClientRegistry;
pub use dto::*;
pub use handlers::*;
pub use jwt::*;
pub use keys::get_rsa_private_key_pem;
pub use mtls::{client_cert_policy_layer, ClientCertPolicy, CnfClaim};
pub use provider::*;
pub use settings::AuthSettings;
pub use state::{router, router_with_limits, AuthState};
