//! RS256 access tokens: issue and verify.

use crate::auth::claims::{Claims, UserRole};
use crate::auth::keys::signing_keys;
use crate::auth::mtls::CnfClaim;
use crate::error::AppError;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{decode, encode, Algorithm, Header, Validation};

/// `iss` of every access token.
pub const TOKEN_ISSUER: &str = "astrea-sda-api";
/// `aud` of every access token, and of every client assertion sent to `/v1/auth/token`.
pub const TOKEN_AUDIENCE: &str = "astrea-sda-api";
/// Clock skew tolerated on `exp` and `nbf`.
pub(crate) const LEEWAY_SECS: u64 = 30;

/// Generates a strictly RS256-signed JWT token string and Claims struct with full OIDC/OAuth2 metadata.
pub fn create_jwt_token_full(
    sub: &str,
    role: &str,
    iss: Option<String>,
    aud: Option<String>,
    scope: Option<String>,
    cnf: Option<CnfClaim>,
    ttl_seconds: u64,
) -> Result<(String, Claims), AppError> {
    let sub = sub.trim();
    if sub.is_empty() {
        return Err(AppError::BadRequest("Token subject cannot be empty".into()));
    }
    let role = role.trim();
    if role.is_empty() {
        return Err(AppError::BadRequest("Token role cannot be empty".into()));
    }

    let now = chrono::Utc::now().timestamp() as usize;
    let claims = Claims {
        sub: sub.to_string(),
        iss,
        aud,
        exp: now.saturating_add(ttl_seconds as usize),
        iat: now,
        nbf: Some(now),
        jti: Some(uuid::Uuid::new_v4().to_string()),
        role: role.to_string(),
        roles: Some(vec![role.to_string()]),
        scope,
        cnf,
    };

    let token = encode(
        &Header::new(Algorithm::RS256),
        &claims,
        &signing_keys().encoding,
    )
    .map_err(|e| {
        tracing::error!("cannot sign an access token: {e}");
        AppError::InternalServerError("Could not issue an access token".into())
    })?;

    Ok((token, claims))
}

/// Generates a strictly RS256-signed JWT token string and Claims struct with default scopes.
pub fn create_jwt_token(
    sub: &str,
    role: &str,
    ttl_seconds: u64,
) -> Result<(String, Claims), AppError> {
    create_jwt_token_bound(sub, role, None, ttl_seconds)
}

/// Generates a strictly RS256-signed JWT token bound to an RFC 8705 mTLS client certificate thumbprint.
pub fn create_jwt_token_bound(
    sub: &str,
    role: &str,
    cnf: Option<CnfClaim>,
    ttl_seconds: u64,
) -> Result<(String, Claims), AppError> {
    let scope = UserRole::from_name(role)
        .unwrap_or(UserRole::Viewer)
        .scope();
    create_jwt_token_full(
        sub,
        role,
        Some(TOKEN_ISSUER.to_string()),
        Some(TOKEN_AUDIENCE.to_string()),
        Some(scope.to_string()),
        cnf,
        ttl_seconds,
    )
}

/// RS256 only, with `iss`, `aud`, `exp`, `nbf` and `sub` required and checked.
pub fn decode_jwt_token(token: &str) -> Result<Claims, AppError> {
    verify_access_token(token)
        .map_err(|_| AppError::Unauthorized("Invalid or expired access token".into()))
}

/// Same as `decode_jwt_token`, with the rejection reason for the audit log.
pub(crate) fn verify_access_token(token: &str) -> Result<Claims, &'static str> {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = LEEWAY_SECS;
    validation.validate_nbf = true;
    validation.set_issuer(&[TOKEN_ISSUER]);
    validation.set_audience(&[TOKEN_AUDIENCE]);
    validation.set_required_spec_claims(&["exp", "nbf", "iss", "aud", "sub"]);

    let claims = decode::<Claims>(token, &signing_keys().decoding, &validation)
        .map_err(|e| rejection_reason(&e))?
        .claims;
    if claims.sub.trim().is_empty() {
        return Err("empty_subject");
    }
    Ok(claims)
}

/// A fixed name per failure. The library's own messages can quote the token.
pub(crate) fn rejection_reason(error: &jsonwebtoken::errors::Error) -> &'static str {
    match error.kind() {
        ErrorKind::ExpiredSignature => "expired",
        ErrorKind::ImmatureSignature => "not_yet_valid",
        ErrorKind::InvalidSignature => "bad_signature",
        ErrorKind::InvalidIssuer => "wrong_issuer",
        ErrorKind::InvalidAudience => "wrong_audience",
        ErrorKind::InvalidSubject => "wrong_subject",
        ErrorKind::InvalidAlgorithm | ErrorKind::InvalidAlgorithmName => "wrong_algorithm",
        ErrorKind::MissingRequiredClaim(_) => "missing_claim",
        _ => "malformed",
    }
}
