//! The auth contract at the HTTP boundary: what must be refused, and the few things that are not.

use astrea_sda_api::auth::{
    self, client_cert_policy_layer, create_jwt_token, create_jwt_token_bound,
    create_jwt_token_full, get_rsa_private_key_pem, AuthState, ClientRegistry, CnfClaim,
    SupabaseAuthProvider, UserRole,
};
use astrea_sda_api::config::Environment;
use axum::{
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    routing::post,
    Json, Router,
};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::RsaPrivateKey;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock};
use tower::ServiceExt;

const CLIENT: &str = "ground-station-1";
const BOUND_CLIENT: &str = "ground-station-mtls";
const CERT_HEX: &str = "8f3c7e91a02b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d";
/// The same 32 bytes in base64url, the RFC 8705 form (computed independently of the code).
const CERT_B64: &str = "jzx-kaArPE1eb3qLnA0eLzpLXG1-j5oLHC0-T1prfI0";
const CERT_HEADER: &str = "x-client-cert-fingerprint";

struct ClientKey {
    private: EncodingKey,
    public_pem: String,
}

fn client_key() -> &'static ClientKey {
    static KEY: OnceLock<ClientKey> = OnceLock::new();
    KEY.get_or_init(|| {
        let key = RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).unwrap();
        let private_pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        ClientKey {
            private: EncodingKey::from_rsa_pem(private_pem.as_bytes()).unwrap(),
            public_pem: key
                .to_public_key()
                .to_public_key_pem(LineEnding::LF)
                .unwrap(),
        }
    })
}

fn server_key() -> EncodingKey {
    EncodingKey::from_rsa_pem(get_rsa_private_key_pem().as_bytes()).unwrap()
}

/// Built-in accounts plus two editor clients, one of them bound to a certificate.
fn state_with_clients() -> AuthState {
    let pem = &client_key().public_pem;
    let registry = json!([
        {"clientId": CLIENT, "publicKeyPem": pem, "role": "editor"},
        {"clientId": BOUND_CLIENT, "publicKeyPem": pem, "role": "editor", "certThumbprint": CERT_HEX},
    ]);
    let mut state = AuthState::development();
    state.clients = Arc::new(ClientRegistry::from_json(&registry.to_string()).unwrap());
    state
}

fn app(state: AuthState) -> Router {
    let policy = client_cert_policy_layer(&state.settings);
    Router::new()
        .nest("/v1/auth", auth::router(state))
        .layer(policy)
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    }
}

async fn post_json(app: &Router, path: &str, cert: Option<&str>, body: Value) -> Reply {
    let mut request =
        Request::post(format!("/v1/auth/{path}")).header("content-type", "application/json");
    if let Some(cert) = cert {
        request = request.header(CERT_HEADER, cert);
    }
    send(app, request.body(Body::from(body.to_string())).unwrap()).await
}

async fn login(app: &Router, email: &str, password: &str) -> Reply {
    post_json(
        app,
        "login",
        None,
        json!({"email": email, "password": password}),
    )
    .await
}

async fn me(app: &Router, token: &str, cert: Option<&str>) -> Reply {
    let mut request =
        Request::get("/v1/auth/me").header("authorization", format!("Bearer {token}"));
    if let Some(cert) = cert {
        request = request.header(CERT_HEADER, cert);
    }
    send(app, request.body(Body::empty()).unwrap()).await
}

fn assertion_claims(client: &str) -> Value {
    let now = chrono::Utc::now().timestamp();
    json!({
        "iss": client, "sub": client, "aud": "astrea-sda-api",
        "iat": now, "exp": now + 300, "jti": uuid::Uuid::new_v4().to_string(),
    })
}

fn sign(claims: &Value, key: &EncodingKey) -> String {
    encode(&Header::new(Algorithm::RS256), claims, key).unwrap()
}

fn exchange_body(assertion: &str) -> Value {
    json!({
        "grantType": "client_credentials",
        "clientAssertionType": "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
        "clientAssertion": assertion,
    })
}

async fn exchange(app: &Router, cert: Option<&str>, assertion: &str) -> Reply {
    post_json(app, "token", cert, exchange_body(assertion)).await
}

// --- Signup ---------------------------------------------------------------------------------

#[tokio::test]
async fn signup_ignores_a_requested_role_and_creates_a_viewer() {
    let app = app(AuthState::development());
    let reply = post_json(
        &app,
        "signup",
        None,
        json!({"email": "Mallory@Example.org", "password": "a long enough one", "role": "admin"}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["claims"]["role"], "viewer");
    assert_eq!(reply.body["claims"]["scope"], "read:satellites");

    let reply = login(&app, "mallory@example.org", "a long enough one").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["claims"]["role"], "viewer");
}

#[tokio::test]
async fn signup_is_forbidden_when_disabled() {
    let mut state = AuthState::development();
    state.settings.allow_signup = false;
    let app = app(state);
    let body = json!({"email": "new@example.org", "password": "a long enough one"});
    let reply = post_json(&app, "signup", None, body).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = login(&app, "new@example.org", "a long enough one").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn signup_enforces_the_password_policy_and_hides_why_an_address_fails() {
    let app = app(AuthState::development());
    for password in ["elevenchars".to_string(), "x".repeat(129)] {
        let body = json!({"email": "new@example.org", "password": password});
        let reply = post_json(&app, "signup", None, body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    }
    let body = json!({"email": "admin@astrea.local", "password": "a long enough one"});
    let reply = post_json(&app, "signup", None, body).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.body["error"], "Registration could not be completed");
}

// --- Login ----------------------------------------------------------------------------------

#[tokio::test]
async fn an_account_locks_after_ten_failures_even_for_the_right_password() {
    let app = app(AuthState::development());
    for email in ["editor@astrea.local", "nobody@astrea.local"] {
        for _ in 0..10 {
            let reply = login(&app, email, "wrong").await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
            assert_eq!(reply.body["error"], "Invalid email or password");
        }
        // Case and padding do not make it a different account.
        let reply = login(&app, &format!(" {} ", email.to_uppercase()), "password123").await;
        assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
        let retry_after: u64 = reply.headers["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=900).contains(&retry_after), "{retry_after}");
        assert_eq!(reply.headers["cache-control"], "no-store");
    }
    let reply = login(&app, "admin@astrea.local", "password123").await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn a_successful_login_resets_the_failure_count() {
    let app = app(AuthState::development());
    for _ in 0..2 {
        for _ in 0..9 {
            login(&app, "viewer@astrea.local", "wrong").await;
        }
        let reply = login(&app, "viewer@astrea.local", "password123").await;
        assert_eq!(reply.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn parallel_guesses_cannot_outrun_the_lockout() {
    let app = app(AuthState::development());
    let guesses: Vec<_> = (0..30)
        .map(|_| {
            let app = app.clone();
            tokio::spawn(async move { login(&app, "editor@astrea.local", "wrong").await.status })
        })
        .collect();
    let mut answered = 0;
    for guess in guesses {
        if guess.await.unwrap() == StatusCode::UNAUTHORIZED {
            answered += 1;
        }
    }
    assert_eq!(answered, 10);
}

#[tokio::test]
async fn every_auth_response_forbids_caching() {
    let app = app(state_with_clients());
    let token = create_jwt_token("u", "viewer", 60).unwrap().0;
    let malformed = Request::post("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from("{"))
        .unwrap();
    let assertion = sign(&assertion_claims(CLIENT), &client_key().private);
    for (reply, status) in [
        (login(&app, "admin@astrea.local", "password123").await, 200),
        (login(&app, "admin@astrea.local", "wrong").await, 401),
        (exchange(&app, None, &assertion).await, 200),
        (exchange(&app, None, "x").await, 401),
        (me(&app, &token, None).await, 200),
        (me(&app, "x", None).await, 401),
        (post_json(&app, "signup", None, json!({})).await, 422),
        (send(&app, malformed).await, 400),
    ] {
        assert_eq!(reply.status.as_u16(), status);
        assert_eq!(reply.headers["cache-control"], "no-store", "{status}");
    }
}

// --- Access tokens --------------------------------------------------------------------------

#[tokio::test]
async fn issued_tokens_carry_the_full_claim_set_and_the_configured_lifetime() {
    let mut state = AuthState::development();
    state.settings.access_token_ttl = std::time::Duration::from_secs(120);
    let app = app(state);
    let first = login(&app, "admin@astrea.local", "password123").await.body;
    let second = login(&app, "admin@astrea.local", "password123").await.body;
    let claims = &first["claims"];
    assert_eq!(first["expiresIn"], 120);
    assert_eq!(claims["iss"], "astrea-sda-api");
    assert_eq!(claims["aud"], "astrea-sda-api");
    assert_eq!(claims["nbf"], claims["iat"]);
    assert_eq!(
        claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
        120
    );
    assert_ne!(claims["jti"], second["claims"]["jti"]);
}

#[tokio::test]
async fn tokens_with_missing_or_wrong_registered_claims_are_rejected() {
    let app = app(AuthState::development());
    let now = chrono::Utc::now().timestamp();
    let valid = json!({
        "sub": "u", "role": "admin", "scope": "read:satellites",
        "iss": "astrea-sda-api", "aud": "astrea-sda-api",
        "iat": now, "nbf": now, "exp": now + 60,
    });
    assert_eq!(
        me(&app, &sign(&valid, &server_key()), None).await.status,
        StatusCode::OK
    );
    assert_eq!(
        me(&app, &sign(&valid, &client_key().private), None)
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "signed by another key"
    );
    for (claim, wrong) in [
        ("iss", json!("https://evil.example")),
        ("aud", json!("another-api")),
        ("exp", json!(now - 31)),
        ("nbf", json!(now + 60)),
        ("sub", json!(" ")),
    ] {
        for value in [Some(wrong), None] {
            let mut claims = valid.clone();
            match &value {
                Some(v) => claims[claim] = v.clone(),
                None => {
                    claims.as_object_mut().unwrap().remove(claim);
                }
            }
            let reply = me(&app, &sign(&claims, &server_key()), None).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{claim}={value:?}");
            assert_eq!(reply.body["error"], "Invalid or expired access token");
        }
    }
}

#[test]
fn a_role_is_worth_only_the_scopes_in_the_token() {
    let claims = |scope: Option<&str>| {
        create_jwt_token_full("u", "admin", None, None, scope.map(String::from), None, 60)
            .unwrap()
            .1
    };
    let narrowed = claims(Some("read:satellites"));
    assert!(narrowed.require_role(UserRole::Viewer).is_ok());
    assert!(narrowed.require_role(UserRole::Editor).is_err());
    assert!(narrowed.require_role(UserRole::Admin).is_err());
    assert!(claims(None).require_role(UserRole::Viewer).is_err());

    let (_, viewer) = create_jwt_token("u", "viewer", 60).unwrap();
    assert!(viewer.require_role(UserRole::Editor).is_err());
}

// --- Machine clients ------------------------------------------------------------------------

#[tokio::test]
async fn a_registered_client_gets_its_registered_role_once_per_assertion() {
    let app = app(state_with_clients());
    // Claims the client adds about itself change nothing.
    let mut claims = assertion_claims(CLIENT);
    claims["role"] = json!("admin");
    claims["scope"] = json!("admin:satellites");
    let assertion = sign(&claims, &client_key().private);

    let reply = exchange(&app, None, &assertion).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let granted = &reply.body["claims"];
    assert_eq!(granted["sub"], CLIENT);
    assert_eq!(granted["role"], "editor");
    assert_eq!(granted["scope"], "read:satellites write:satellites");
    assert!(granted.get("cnf").is_none());
    let token = reply.body["token"].as_str().unwrap();
    assert_eq!(me(&app, token, None).await.status, StatusCode::OK);

    let replay = exchange(&app, None, &assertion).await;
    assert_eq!(replay.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_requested_scope_only_narrows() {
    let app = app(state_with_clients());
    let assertion = sign(&assertion_claims(CLIENT), &client_key().private);
    let mut body = exchange_body(&assertion);

    body["scope"] = json!("read:satellites admin:satellites");
    let reply = post_json(&app, "token", None, body.clone()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);

    body["scope"] = json!("read:satellites");
    let reply = post_json(&app, "token", None, body).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body["claims"]["scope"], "read:satellites");
}

#[tokio::test]
async fn invalid_assertions_are_rejected() {
    let app = app(state_with_clients());
    let key = &client_key().private;
    let now = chrono::Utc::now().timestamp();
    let with = |claim: &str, value: Value| {
        let mut claims = assertion_claims(CLIENT);
        claims[claim] = value;
        sign(&claims, key)
    };
    let without = |claim: &str| {
        let mut claims = assertion_claims(CLIENT);
        claims.as_object_mut().unwrap().remove(claim);
        sign(&claims, key)
    };
    let cases = [
        (
            "access token",
            create_jwt_token(CLIENT, "admin", 60).unwrap().0,
        ),
        ("server key", sign(&assertion_claims(CLIENT), &server_key())),
        (
            "unregistered client",
            sign(&assertion_claims("nobody"), key),
        ),
        ("sub differs", with("sub", json!("someone-else"))),
        ("wrong aud", with("aud", json!("another-api"))),
        ("expired", with("exp", json!(now - 31))),
        ("lifetime over 5 minutes", with("exp", json!(now + 301))),
        ("issued in the future", with("iat", json!(now + 120))),
        ("empty jti", with("jti", json!(""))),
        ("no jti", without("jti")),
        ("no iat", without("iat")),
        ("no exp", without("exp")),
        ("no aud", without("aud")),
        ("no sub", without("sub")),
        ("not a token", "a.b.c".to_string()),
    ];
    for (name, assertion) in cases {
        let reply = exchange(&app, None, &assertion).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{name}");
        assert_eq!(
            reply.body["error"], "Client authentication failed",
            "{name}"
        );
    }
}

#[tokio::test]
async fn without_registered_clients_every_exchange_is_unauthorized() {
    let app = app(AuthState::development());
    let assertion = sign(&assertion_claims(CLIENT), &client_key().private);
    let reply = exchange(&app, None, &assertion).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn form_encoded_requests_get_an_rfc_6749_response() {
    let app = app(state_with_clients());
    let assertion = sign(&assertion_claims(CLIENT), &client_key().private);
    let body = format!(
        "grant_type=client_credentials&scope=read%3Asatellites\
         &client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer\
         &client_assertion={assertion}"
    );
    let request = Request::post("/v1/auth/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["token_type"], "Bearer");
    assert_eq!(reply.body["expires_in"], 3600);
    assert_eq!(reply.body["scope"], "read:satellites");
    let token = reply.body["access_token"].as_str().unwrap();
    assert_eq!(me(&app, token, None).await.status, StatusCode::OK);
}

// --- Certificate binding --------------------------------------------------------------------

#[tokio::test]
async fn a_certificate_client_gets_a_token_that_only_works_with_its_certificate() {
    let mut state = state_with_clients();
    state.settings.trust_client_cert_header = true;
    let app = app(state);
    let assertion = sign(&assertion_claims(BOUND_CLIENT), &client_key().private);
    let other = "00".repeat(32);

    // Refusals for the certificate do not use up the assertion.
    for cert in [None, Some(""), Some("garbage"), Some(other.as_str())] {
        let reply = exchange(&app, cert, &assertion).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{cert:?}");
    }
    let reply = exchange(&app, Some(CERT_HEX), &assertion).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.body["claims"]["cnf"]["x5t#S256"], CERT_B64);

    let token = reply.body["token"].as_str().unwrap();
    for cert in [CERT_HEX, CERT_B64] {
        assert_eq!(me(&app, token, Some(cert)).await.status, StatusCode::OK);
    }
    for cert in [None, Some(""), Some("garbage"), Some(other.as_str())] {
        let reply = me(&app, token, cert).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{cert:?}");
    }
}

#[tokio::test]
async fn an_untrusted_certificate_header_proves_nothing() {
    let state = state_with_clients();
    let bound = create_jwt_token_bound("u", "viewer", Some(CnfClaim::new(CERT_B64.into())), 60)
        .unwrap()
        .0;
    let trusting = app(state.clone());
    let reply = me(&trusting, &bound, Some(CERT_HEX)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    // No policy installed at all counts as untrusted.
    let bare = Router::new().nest("/v1/auth", auth::router(state));
    let reply = me(&bare, &bound, Some(CERT_HEX)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    let assertion = sign(&assertion_claims(BOUND_CLIENT), &client_key().private);
    let reply = exchange(&trusting, Some(CERT_HEX), &assertion).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);

    // An ordinary client is not bound to whatever the header says.
    let assertion = sign(&assertion_claims(CLIENT), &client_key().private);
    let reply = exchange(&trusting, Some(CERT_HEX), &assertion).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.body["claims"].get("cnf").is_none());
}

// --- Supabase -------------------------------------------------------------------------------

/// A stand-in for GoTrue: the role a user wrote into `user_metadata` is always `admin`.
async fn supabase_app() -> Router {
    async fn token(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
        if body["password"] != "a long enough one" {
            return (StatusCode::BAD_REQUEST, Json(json!({})));
        }
        let app_metadata = match body["email"].as_str().unwrap() {
            "editor@example.org" => json!({"role": "editor", "provider": "email"}),
            _ => json!({"provider": "email"}),
        };
        let user = json!({
            "id": "11111111-2222-3333-4444-555555555555", "role": "authenticated",
            "app_metadata": app_metadata, "user_metadata": {"role": "admin"},
        });
        let session = json!({"access_token": "supabase-token", "expires_in": 99999, "user": user});
        (StatusCode::OK, Json(session))
    }
    async fn signup(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
        match body["email"].as_str().unwrap() {
            "taken@example.org" => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error_code": "user_already_exists"})),
            ),
            "outage@example.org" => (StatusCode::BAD_GATEWAY, Json(json!({}))),
            email => (
                StatusCode::OK,
                Json(json!({"id": "x", "email": email, "confirmation_sent_at": "now"})),
            ),
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let gotrue = Router::new()
        .route("/auth/v1/token", post(token))
        .route("/auth/v1/signup", post(signup));
    tokio::spawn(async move { axum::serve(listener, gotrue).await });

    let mut state = AuthState::development();
    state.provider =
        Arc::new(SupabaseAuthProvider::new(Environment::Development, &url, "anon").unwrap());
    app(state)
}

#[tokio::test]
async fn supabase_logins_get_our_token_with_the_role_from_app_metadata() {
    let app = supabase_app().await;
    for (email, role) in [
        ("editor@example.org", "editor"),
        ("someone@example.org", "viewer"),
    ] {
        let reply = login(&app, email, "a long enough one").await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["claims"]["role"], role);
        assert_eq!(reply.body["claims"]["iss"], "astrea-sda-api");
        assert_eq!(reply.body["expiresIn"], 3600);
        let token = reply.body["token"].as_str().unwrap();
        let profile = me(&app, token, None).await;
        assert_eq!(profile.status, StatusCode::OK);
        assert_eq!(profile.body["role"], role);
    }
    let reply = login(&app, "editor@example.org", "wrong").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn supabase_signup_awaiting_confirmation_issues_no_token() {
    let app = supabase_app().await;
    let body = json!({"email": "new@example.org", "password": "a long enough one"});
    let reply = post_json(&app, "signup", None, body).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);
    assert!(reply.body.get("token").is_none());
    assert!(reply.body["message"].is_string());
}

#[tokio::test]
async fn a_refused_signup_is_a_400_and_an_account_store_outage_a_503() {
    let app = supabase_app().await;
    for (email, status) in [
        ("taken@example.org", StatusCode::BAD_REQUEST),
        ("outage@example.org", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let body = json!({"email": email, "password": "a long enough one"});
        let reply = post_json(&app, "signup", None, body).await;
        assert_eq!(reply.status, status, "{}", reply.body);
    }
}
