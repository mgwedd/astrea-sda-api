use crate::auth::audit::{self, FAILURE, SUCCESS};
use crate::auth::clients::{RefusalKind, Spend};
use crate::auth::jwt::{create_jwt_token_full, TOKEN_AUDIENCE, TOKEN_ISSUER};
use crate::auth::mtls::CnfClaim;
use crate::auth::password::{check_policy, MAX_PASSWORD_CHARS};
use crate::auth::provider::{normalize_email, Registration};
use crate::auth::state::AuthState;
use crate::auth::{
    AuthResponse, Claims, ClientAssertionRequest, LoginRequest, SignupPendingResponse,
    SignupRequest, UserRole,
};
use crate::error::AppError;
use axum::{
    async_trait,
    extract::{FromRequest, FromRequestParts, Request, State},
    http::{
        header::{CONTENT_TYPE, RETRY_AFTER},
        request::Parts,
        HeaderMap, StatusCode,
    },
    response::{IntoResponse, Response},
    Form, Json,
};
use std::time::{Duration, Instant};

/// Signs a token for an authenticated principal, with the API's issuer, audience and lifetime.
fn issue(
    state: &AuthState,
    subject: &str,
    role: UserRole,
    scope: &str,
    cnf: Option<CnfClaim>,
) -> Result<AuthResponse, AppError> {
    let ttl = state.settings.access_token_ttl.as_secs();
    let (token, claims) = create_jwt_token_full(
        subject,
        role.as_str(),
        Some(TOKEN_ISSUER.to_string()),
        Some(TOKEN_AUDIENCE.to_string()),
        Some(scope.to_string()),
        cnf,
        ttl,
    )?;
    Ok(AuthResponse {
        token,
        token_type: "Bearer".to_string(),
        expires_in: ttl as usize,
        claims,
    })
}

/// Developer Account Registration
///
/// Registers a new developer account and issues an RS256 JWT Bearer token. New accounts always have the `viewer` role. Disabled unless the server is configured to allow self-registration.
#[utoipa::path(
    post,
    path = "/v1/auth/signup",
    operation_id = "signupHandler",
    request_body = SignupRequest,
    responses(
        (status = 200, description = "Developer account registered and JWT token issued", body = AuthResponse),
        (status = 202, description = "Account created; its email address must be confirmed before logging in", body = SignupPendingResponse),
        (status = 400, description = "Invalid email or password, or the registration could not be completed", body = ErrorResponse),
        (status = 403, description = "Self-registration is disabled", body = ErrorResponse),
        (status = 503, description = "The account store is unavailable", body = ErrorResponse)
    ),
    tag = "Authentication"
)]
pub async fn signup_handler(
    State(state): State<AuthState>,
    ClientAddr(client): ClientAddr,
    Json(payload): Json<SignupRequest>,
) -> Result<Response, AppError> {
    let viewer = UserRole::Viewer;
    if !state.settings.allow_signup {
        audit::record("signup", FAILURE, "", "", "signup_disabled", &client);
        return Err(AppError::Forbidden("Self-registration is disabled".into()));
    }
    let email = normalize_email(&payload.email)
        .ok_or_else(|| AppError::BadRequest("Valid email is required".into()))?;
    check_policy(&payload.password).map_err(AppError::BadRequest)?;

    match state.provider.register(&email, &payload.password).await {
        Ok(Registration::Created(account)) => {
            let response = issue(&state, &account.subject, viewer, viewer.scope(), None)?;
            audit::record(
                "signup",
                SUCCESS,
                &email,
                viewer.as_str(),
                "created",
                &client,
            );
            Ok(Json(response).into_response())
        }
        Ok(Registration::PendingConfirmation) => {
            audit::record(
                "signup",
                SUCCESS,
                &email,
                "",
                "pending_confirmation",
                &client,
            );
            let body = SignupPendingResponse {
                message: "Confirm your email address, then log in".into(),
            };
            Ok((StatusCode::ACCEPTED, Json(body)).into_response())
        }
        // A taken address and a rejected registration share one response. A store that cannot
        // be reached is a 503, which does not say whether the address exists.
        Ok(Registration::Rejected(reason)) => {
            audit::record("signup", FAILURE, &email, "", &reason, &client);
            Err(AppError::BadRequest(
                "Registration could not be completed".into(),
            ))
        }
        Err(detail) => {
            audit::record("signup", FAILURE, &email, "", &detail, &client);
            Err(AppError::ServiceUnavailable(
                "Registration is temporarily unavailable".into(),
            ))
        }
    }
}

/// Developer Account Login & JWT Token Generation
///
/// Authenticates developer account credentials and returns an RS256 JWT Bearer token for API access and Swagger UI authorization. Repeated failures lock the account for a while.
#[utoipa::path(
    post,
    path = "/v1/auth/login",
    operation_id = "loginHandler",
    request_body = LoginRequest,
    responses(
        (status = 200, description = "Authenticated successfully and JWT token issued", body = AuthResponse),
        (status = 401, description = "Unauthorized - Invalid email or password", body = ErrorResponse),
        (status = 429, description = "Too many failed logins for this account; see Retry-After", body = ErrorResponse),
        (status = 503, description = "The account store is unavailable", body = ErrorResponse)
    ),
    tag = "Authentication"
)]
pub async fn login_handler(
    State(state): State<AuthState>,
    ClientAddr(client): ClientAddr,
    Json(payload): Json<LoginRequest>,
) -> Result<Response, AppError> {
    let rejected = || AppError::Unauthorized("Invalid email or password".into());

    let Some(email) = normalize_email(&payload.email) else {
        audit::record("login", FAILURE, "", "", "invalid_email", &client);
        return Err(rejected());
    };
    if payload.password.chars().count() > MAX_PASSWORD_CHARS {
        audit::record("login", FAILURE, &email, "", "password_too_long", &client);
        return Err(rejected());
    }
    if let Some(remaining) = state.lockout.refusal(&email, &client, Instant::now()) {
        return Ok(locked(&email, &client, remaining));
    }
    if let Some(delay) = state.lockout.slowdown(&email, Instant::now()) {
        tokio::time::sleep(delay).await;
    }

    let account = state
        .provider
        .authenticate(&email, &payload.password)
        .await
        .map_err(|detail| {
            audit::record("login", FAILURE, &email, "", &detail, &client);
            AppError::ServiceUnavailable("Login is temporarily unavailable".into())
        })?;

    // Checked again because parallel guesses may have locked this address while this one ran.
    if let Some(remaining) = state.lockout.refusal(&email, &client, Instant::now()) {
        return Ok(locked(&email, &client, remaining));
    }
    let Some(account) = account else {
        audit::record("login", FAILURE, &email, "", "invalid_credentials", &client);
        if state
            .lockout
            .record_failure(&email, &client, Instant::now())
        {
            audit::record("lockout", FAILURE, &email, "", "too_many_failures", &client);
        }
        return Err(rejected());
    };

    state.lockout.reset(&email, &client);
    let response = issue(
        &state,
        &account.subject,
        account.role,
        account.role.scope(),
        None,
    )?;
    audit::record(
        "login",
        SUCCESS,
        &email,
        account.role.as_str(),
        "authenticated",
        &client,
    );
    Ok(Json(response).into_response())
}

fn locked(email: &str, client: &str, remaining: Duration) -> Response {
    audit::record("login", FAILURE, email, "", "account_locked", client);
    let seconds = remaining.as_secs() + 1;
    let error = AppError::TooManyRequests("Too many failed logins; try again later".into());
    ([(RETRY_AFTER, seconds.to_string())], error).into_response()
}

/// A token request in either encoding: this API's camelCase JSON, or the form encoding that
/// RFC 6749 clients send (which is answered in RFC 6749 terms).
pub struct TokenRequest {
    body: ClientAssertionRequest,
    form: bool,
}

#[async_trait]
impl<S: Send + Sync> FromRequest<S> for TokenRequest {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let form = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/x-www-form-urlencoded"));
        let body = if form {
            let Form(body) = Form::from_request(req, state)
                .await
                .map_err(IntoResponse::into_response)?;
            body
        } else {
            let Json(body) = Json::from_request(req, state)
                .await
                .map_err(IntoResponse::into_response)?;
            body
        };
        Ok(Self { body, form })
    }
}

/// RFC 7523 Private Key JWT Client Assertion M2M Token Exchange
///
/// Authenticates a registered machine client by an assertion signed with its own RSA private key and returns an RS256 JWT Bearer token with the role registered for that client. The assertion needs `iss` and `sub` equal to the client id, `aud` equal to `astrea-sda-api`, `exp` at most 5 minutes after `iat`, and a `jti` that is accepted once. A client registered with a certificate thumbprint must connect with that certificate and receives a certificate-bound token. Also accepts the standard `application/x-www-form-urlencoded` parameters (`grant_type`, `client_assertion_type`, `client_assertion`, `scope`), answered with `access_token`, `token_type`, `expires_in` and `scope`.
#[utoipa::path(
    post,
    path = "/v1/auth/token",
    operation_id = "tokenExchangeHandler",
    request_body = ClientAssertionRequest,
    responses(
        (status = 200, description = "M2M Client assertion verified and JWT Bearer token issued", body = AuthResponse),
        (status = 400, description = "Unsupported grant or assertion type, or a scope the client may not use", body = ErrorResponse),
        (status = 401, description = "Unauthorized - Unknown client, or an assertion that is invalid, expired or already used", body = ErrorResponse),
        (status = 503, description = "The assertion store is full or unreachable", body = ErrorResponse)
    ),
    tag = "Authentication"
)]
pub async fn token_exchange_handler(
    State(state): State<AuthState>,
    ClientAddr(client): ClientAddr,
    headers: HeaderMap,
    TokenRequest { body, form }: TokenRequest,
) -> Result<Response, AppError> {
    let now = chrono::Utc::now().timestamp() as u64;
    let trust_header = state.settings.trust_client_cert_header;
    let grant = state
        .clients
        .authenticate(&body, &headers, trust_header, now)
        .map_err(|refusal| {
            audit::record(
                "token_exchange",
                FAILURE,
                &refusal.client_id,
                "",
                refusal.reason,
                &client,
            );
            match refusal.kind {
                RefusalKind::BadRequest(message) => AppError::BadRequest(message.into()),
                RefusalKind::Unauthorized => {
                    AppError::Unauthorized("Client authentication failed".into())
                }
            }
        })?;

    match state
        .replay
        .spend(&grant.client_id, &grant.jti, grant.valid_until, now)
        .await
    {
        Ok(Spend::Fresh) => {}
        Ok(Spend::Replayed) => {
            audit::record(
                "token_exchange",
                FAILURE,
                &grant.client_id,
                "",
                "replayed",
                &client,
            );
            return Err(AppError::Unauthorized(
                "Client authentication failed".into(),
            ));
        }
        Ok(Spend::Full) => {
            audit::record(
                "token_exchange",
                FAILURE,
                &grant.client_id,
                "",
                "replay_cache_full",
                &client,
            );
            return Err(AppError::ServiceUnavailable(
                "Too many token requests; try again later".into(),
            ));
        }
        Err(detail) => {
            audit::record(
                "token_exchange",
                FAILURE,
                &grant.client_id,
                "",
                &detail,
                &client,
            );
            return Err(AppError::ServiceUnavailable(
                "Token exchange is temporarily unavailable".into(),
            ));
        }
    }

    let response = issue(
        &state,
        &grant.client_id,
        grant.role,
        &grant.scope,
        grant.cnf,
    )?;
    audit::record(
        "token_exchange",
        SUCCESS,
        &grant.client_id,
        grant.role.as_str(),
        "authenticated",
        &client,
    );
    if form {
        return Ok(Json(serde_json::json!({
            "access_token": response.token,
            "token_type": response.token_type,
            "expires_in": response.expires_in,
            "scope": grant.scope,
        }))
        .into_response());
    }
    Ok(Json(response).into_response())
}

/// The client address the rate limiter charged, or the socket peer when limits are off.
pub struct ClientAddr(pub String);

#[async_trait]
impl<S: Send + Sync> FromRequestParts<S> for ClientAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            crate::services::ratelimit::middleware::client_for_audit(parts),
        ))
    }
}

/// Get Current Authenticated Developer Profile
///
/// Returns decoded JWT claims and profile info for the authenticated caller.
#[utoipa::path(
    get,
    path = "/v1/auth/me",
    operation_id = "getCurrentUser",
    responses(
        (status = 200, description = "Decoded caller JWT claims", body = Claims),
        (status = 401, description = "Unauthorized - Invalid or missing Bearer token", body = ErrorResponse)
    ),
    security(("bearer_auth" = [])),
    tag = "Authentication"
)]
pub async fn me_handler(claims: Claims) -> Result<Json<Claims>, AppError> {
    Ok(Json(claims))
}
