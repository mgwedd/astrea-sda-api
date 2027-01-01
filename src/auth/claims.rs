//! JWT Claims & Role-Based Access Control (RBAC) Module

use crate::auth::audit;
use crate::auth::jwt::verify_access_token;
use crate::auth::mtls::{verify_mtls_cert_binding, CnfClaim};
use crate::error::AppError;
use axum::{
    async_trait,
    extract::FromRequestParts,
    http::{header::AUTHORIZATION, request::Parts},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Modern OAuth 2.0 / OIDC Role Hierarchy for Satellite API RBAC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    /// Read-only access to satellite data and astrodynamics calculations.
    Viewer,
    /// Read and write access to create/update satellites and trigger sync pipelines.
    Editor,
    /// Full administrative access including destructive deletion.
    Admin,
}

impl UserRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            UserRole::Viewer => "viewer",
            UserRole::Editor => "editor",
            UserRole::Admin => "admin",
        }
    }

    /// Role for a stored or claimed name, including the accepted aliases.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "admin" | "superuser" => Some(UserRole::Admin),
            "editor" | "operator" | "writer" => Some(UserRole::Editor),
            "viewer" | "reader" | "user" => Some(UserRole::Viewer),
            _ => None,
        }
    }

    /// Every scope the role grants, space-separated.
    pub fn scope(&self) -> &'static str {
        match self {
            UserRole::Viewer => "read:satellites",
            UserRole::Editor => "read:satellites write:satellites",
            UserRole::Admin => "read:satellites write:satellites admin:satellites",
        }
    }

    /// The one scope an action at this level needs.
    pub fn required_scope(&self) -> &'static str {
        match self {
            UserRole::Viewer => "read:satellites",
            UserRole::Editor => "write:satellites",
            UserRole::Admin => "admin:satellites",
        }
    }
}

/// JWT Claims payload structure containing standard OIDC and OAuth 2.0 claim fields.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct Claims {
    /// Subject (User ID, username, or client service ID)
    pub sub: String,
    /// Token issuer (OIDC issuer URI or auth server ID)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    /// Token audience (target API audience)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    /// Expiration timestamp in seconds since Unix epoch
    pub exp: usize,
    /// Issued-at timestamp in seconds since Unix epoch
    pub iat: usize,
    /// Not-before timestamp in seconds since Unix epoch
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nbf: Option<usize>,
    /// Unique token identifier
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// User role ("viewer", "editor", or "admin")
    #[serde(default)]
    pub role: String,
    /// Optional list of secondary roles
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<String>>,
    /// Space-separated OAuth 2.0 scopes string (e.g. "read:satellites write:satellites admin:satellites")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// RFC 8705 Confirmation claim binding token to client X.509 certificate
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cnf: Option<CnfClaim>,
}

impl Claims {
    /// Evaluates role hierarchy level (Admin: 3 > Editor/Operator: 2 > Viewer/Reader: 1).
    pub fn role_level(&self) -> u8 {
        UserRole::from_name(&self.role).map_or(0, |role| role as u8 + 1)
    }

    /// Role normalised to the canonical name for its level (`superuser` -> `admin`, `reader` -> `viewer`...),
    /// so per-role configuration matches the same aliases `role_level` accepts. Unknown roles pass through lowercased.
    pub fn canonical_role(&self) -> String {
        match UserRole::from_name(&self.role) {
            Some(role) => role.as_str().to_string(),
            None => self.role.to_lowercase(),
        }
    }

    /// Checks whether caller has at least the minimum required role in the hierarchy.
    pub fn has_role(&self, minimum_role: UserRole) -> bool {
        UserRole::from_name(&self.role).is_some_and(|role| role >= minimum_role)
    }

    /// Requires both the role and the scope that goes with it, so that a token issued with a
    /// narrowed scope cannot use the rest of its role. `AppError::Forbidden` otherwise.
    pub fn require_role(&self, minimum_role: UserRole) -> Result<(), AppError> {
        let scope = minimum_role.required_scope();
        let (reason, message) = if !self.has_role(minimum_role) {
            (
                "insufficient_role",
                format!(
                    "Action requires '{:?}' role or higher (caller has '{}')",
                    minimum_role, self.role
                ),
            )
        } else if !self.has_scope(scope) {
            (
                "insufficient_scope",
                format!("Action requires the '{scope}' scope"),
            )
        } else {
            return Ok(());
        };
        audit::record(
            "authorization",
            audit::FAILURE,
            &self.sub,
            &self.role,
            reason,
            "",
        );
        Err(AppError::Forbidden(message))
    }

    /// Checks if token contains a specific OAuth 2.0 scope.
    pub fn has_scope(&self, required_scope: &str) -> bool {
        self.scope
            .as_deref()
            .is_some_and(|scopes| scopes.split_whitespace().any(|s| s == required_scope))
    }
}

#[async_trait]
impl<S> FromRequestParts<S> for Claims
where
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let auth_header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| AppError::Unauthorized("Missing Authorization header".into()))?;

        let token = match auth_header.trim().split_once(' ') {
            Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token.trim(),
            _ => {
                return Err(AppError::Unauthorized(
                    "Invalid Authorization header, expected 'Bearer <token>'".into(),
                ))
            }
        };

        let client = crate::services::ratelimit::middleware::client_for_audit(parts);
        let claims = verify_access_token(token).map_err(|reason| {
            audit::record("token", audit::FAILURE, "", "", reason, &client);
            AppError::Unauthorized("Invalid or expired access token".into())
        })?;

        // Enforce RFC 8705 mTLS Certificate Binding if `cnf` claim is present in token
        if let Some(ref cnf) = claims.cnf {
            verify_mtls_cert_binding(parts, cnf).map_err(|reason| {
                audit::record(
                    "token",
                    audit::FAILURE,
                    &claims.sub,
                    &claims.role,
                    reason,
                    &client,
                );
                AppError::Unauthorized(
                    "Access token is bound to a client certificate this request did not prove"
                        .into(),
                )
            })?;
        }

        Ok(claims)
    }
}
