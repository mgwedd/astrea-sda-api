//! Authentication Request & Response Data Transfer Objects (DTOs)
//!
//! `Debug` is written by hand on everything that carries a password, assertion or token, so a
//! stray `{:?}` cannot put a secret in a log.

use crate::auth::claims::Claims;
use serde::{Deserialize, Serialize};
use std::fmt;
use utoipa::ToSchema;

const REDACTED: &str = "<redacted>";

/// Request body for developer account registration. New accounts are always `viewer`.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SignupRequest {
    /// Developer email address
    pub email: String,
    /// Account password, 12 to 128 characters
    #[schema(min_length = 12, max_length = 128)]
    pub password: String,
}

impl fmt::Debug for SignupRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignupRequest")
            .field("email", &self.email)
            .field("password", &REDACTED)
            .finish()
    }
}

/// Request body for developer account login.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoginRequest {
    /// Developer email address
    pub email: String,
    /// Account password
    pub password: String,
}

impl fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginRequest")
            .field("email", &self.email)
            .field("password", &REDACTED)
            .finish()
    }
}

/// Request body for RFC 7523 Private Key JWT Client Assertion token exchange (M2M authentication).
///
/// The snake_case aliases are the parameter names of RFC 6749/7523, used by form-encoded requests.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClientAssertionRequest {
    /// OAuth 2.0 grant type (must be "client_credentials" or "urn:ietf:params:oauth:grant-type:jwt-bearer")
    #[serde(alias = "grant_type")]
    pub grant_type: String,
    /// Client assertion type (must be "urn:ietf:params:oauth:client-assertion-type:jwt-bearer")
    #[serde(alias = "client_assertion_type")]
    pub client_assertion_type: String,
    /// RS256 JWT signed with the registered client's private key: `iss` and `sub` are the client id,
    /// `aud` is "astrea-sda-api", `exp` is at most 5 minutes after `iat`, and `jti` is single-use
    #[serde(alias = "client_assertion")]
    pub client_assertion: String,
    /// Optional space-separated scopes; may only narrow what the client's role grants
    pub scope: Option<String>,
}

impl fmt::Debug for ClientAssertionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientAssertionRequest")
            .field("grant_type", &self.grant_type)
            .field("client_assertion_type", &self.client_assertion_type)
            .field("client_assertion", &REDACTED)
            .field("scope", &self.scope)
            .finish()
    }
}

/// Response returned upon successful RS256 JWT token generation.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuthResponse {
    /// Encoded RS256 JWT Bearer token
    pub token: String,
    /// Token type (always "Bearer")
    pub token_type: String,
    /// Token lifetime in seconds (e.g. 3600)
    pub expires_in: usize,
    /// Decoded token claims
    pub claims: Claims,
}

impl fmt::Debug for AuthResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthResponse")
            .field("token", &REDACTED)
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field("claims", &self.claims)
            .finish()
    }
}

/// Returned with 202 when the identity provider wants the email address confirmed before the
/// account can log in. No token is issued.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SignupPendingResponse {
    /// What the caller has to do next
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_never_contains_a_secret() {
        let signup = SignupRequest {
            email: "a@b.example".into(),
            password: "S3CRET-value".into(),
        };
        let login = LoginRequest {
            email: "a@b.example".into(),
            password: "S3CRET-value".into(),
        };
        let exchange = ClientAssertionRequest {
            grant_type: "client_credentials".into(),
            client_assertion_type: "t".into(),
            client_assertion: "S3CRET-value".into(),
            scope: None,
        };
        let (_, claims) = crate::auth::create_jwt_token("u", "viewer", 60).unwrap();
        let response = AuthResponse {
            token: "S3CRET-value".into(),
            token_type: "Bearer".into(),
            expires_in: 60,
            claims,
        };
        for text in [
            format!("{signup:?}"),
            format!("{login:?}"),
            format!("{exchange:?}"),
            format!("{response:?}"),
        ] {
            assert!(text.contains(REDACTED), "{text}");
            assert!(!text.contains("S3CRET"), "{text}");
        }
    }
}
