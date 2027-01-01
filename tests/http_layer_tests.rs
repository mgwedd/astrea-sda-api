//! What the HTTP layer gives every route: probes, request ids, size and time limits, panic
//! containment, CORS and response headers.

use astrea_sda_api::{
    auth::AuthState,
    build_router,
    cache::TieredCache,
    config::{CorsPolicy, ServerConfig},
    create_router,
    error::AppError,
    http,
    models::{Satellite, Tle, UpdateSatelliteDto},
    repository::{
        DataProvider, ElementSet, NamedElementSet, Provenance, SatelliteRepository, UpsertOutcome,
    },
    services::ratelimit::RateLimits,
};
use axum::{
    async_trait,
    body::Body,
    http::{header, HeaderMap, Method, Request, StatusCode},
    routing::get,
    Router,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;
use uuid::Uuid;

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("a JSON body")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|v| v.to_str().unwrap())
    }
}

async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: body.to_vec(),
    }
}

fn get_request(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

fn config() -> ServerConfig {
    ServerConfig::from_env().unwrap()
}

async fn app_with(config: &ServerConfig) -> Router {
    build_router(
        SatelliteRepository::new(None).await,
        AuthState::development(),
        RateLimits::disabled(),
        config,
    )
    .unwrap()
}

/// Storage that answers nothing.
struct Down;

fn down<T>() -> Result<T, AppError> {
    Err(AppError::ServiceUnavailable("storage is down".into()))
}

#[async_trait]
impl DataProvider for Down {
    async fn create_satellite(
        &self,
        _: String,
        _: ElementSet,
        _: &Provenance,
    ) -> Result<Satellite, AppError> {
        down()
    }
    async fn get_satellite(&self, _: Uuid) -> Result<Satellite, AppError> {
        down()
    }
    async fn list_satellites(&self) -> Result<Vec<Satellite>, AppError> {
        down()
    }
    async fn update_satellite(
        &self,
        _: Uuid,
        _: UpdateSatelliteDto,
        _: &Provenance,
    ) -> Result<Satellite, AppError> {
        down()
    }
    async fn delete_satellite(&self, _: Uuid) -> Result<(), AppError> {
        down()
    }
    async fn list_tle_history(&self, _: Uuid) -> Result<Vec<Tle>, AppError> {
        down()
    }
    async fn add_tle_history(
        &self,
        _: Uuid,
        _: ElementSet,
        _: &Provenance,
    ) -> Result<(), AppError> {
        down()
    }
    async fn batch_upsert_satellites(
        &self,
        _: Vec<NamedElementSet>,
        _: &Provenance,
    ) -> Result<UpsertOutcome, AppError> {
        down()
    }
    async fn ping(&self) -> Result<(), AppError> {
        down()
    }
}

// ── Probes ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn health_and_ready_answer_without_a_token() {
    let app = create_router(SatelliteRepository::new(None).await);

    let health = send(&app, get_request("/health")).await;
    assert_eq!(health.status, StatusCode::OK);
    assert_eq!(health.json()["status"], "ok");

    let ready = send(&app, get_request("/ready")).await;
    assert_eq!(ready.status, StatusCode::OK);
    assert_eq!(ready.json()["status"], "ready");
}

#[tokio::test]
async fn ready_is_503_when_storage_does_not_answer_and_health_stays_200() {
    let cache = TieredCache::new(None, Duration::from_secs(60)).await;
    let app = http::probes(SatelliteRepository::with_provider(Arc::new(Down), cache));

    let ready = send(&app, get_request("/ready")).await;
    assert_eq!(ready.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(ready.json()["status"], "unavailable");
    // The reason is logged, not handed to an unauthenticated caller.
    assert!(!String::from_utf8_lossy(&ready.body).contains("storage is down"));

    assert_eq!(
        send(&app, get_request("/health")).await.status,
        StatusCode::OK
    );
}

// ── Headers and request ids ─────────────────────────────────────────────────

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let app = create_router(SatelliteRepository::new(None).await);

    for path in ["/health", "/v1/satellites", "/no-such-route"] {
        let reply = send(&app, get_request(path)).await;
        assert_eq!(reply.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(reply.header("x-frame-options"), Some("DENY"));
        assert_eq!(reply.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(
            reply.header("strict-transport-security"),
            Some("max-age=31536000")
        );
        let csp = reply
            .header("content-security-policy")
            .unwrap_or_else(|| panic!("{path} has no content security policy"));
        assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
        assert!(!csp.contains("unsafe-eval"), "{path}: {csp}");
    }
}

#[tokio::test]
async fn api_responses_are_not_cacheable() {
    let app = create_router(SatelliteRepository::new(None).await);
    let reply = send(&app, get_request("/v1/satellites")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.header("cache-control"), Some("no-store"));
}

#[tokio::test]
async fn request_id_is_echoed_or_generated() {
    let app = create_router(SatelliteRepository::new(None).await);

    let supplied = Request::get("/health")
        .header("x-request-id", "trace-1234")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&app, supplied).await.header("x-request-id"),
        Some("trace-1234")
    );

    let first = send(&app, get_request("/health")).await;
    let second = send(&app, get_request("/health")).await;
    let (first, second) = (
        first.header("x-request-id").unwrap().to_string(),
        second.header("x-request-id").unwrap().to_string(),
    );
    assert!(Uuid::parse_str(&first).is_ok(), "{first}");
    assert_ne!(first, second);
}

#[tokio::test]
async fn a_request_id_that_is_not_a_token_is_replaced() {
    let app = create_router(SatelliteRepository::new(None).await);

    for supplied in ["trace 1234", &"a".repeat(65), "id/fold"] {
        let request = Request::get("/health")
            .header("x-request-id", supplied)
            .body(Body::empty())
            .unwrap();
        let id = send(&app, request)
            .await
            .header("x-request-id")
            .unwrap()
            .to_string();
        assert!(Uuid::parse_str(&id).is_ok(), "{supplied:?} -> {id}");
        assert_ne!(id, supplied);
    }
}

#[tokio::test]
async fn a_malformed_login_body_is_json() {
    let app = create_router(SatelliteRepository::new(None).await);
    let request = Request::post("/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("not-json"))
        .unwrap();
    let reply = send(&app, request).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let content_type = reply.header("content-type").unwrap_or("");
    assert!(content_type.contains("json"), "{content_type}");
    assert_eq!(reply.json()["status"], 400);
    assert!(reply.json()["error"].is_string());
}

#[tokio::test]
async fn a_missing_token_names_the_challenge() {
    let app = create_router(SatelliteRepository::new(None).await);
    let reply = send(&app, get_request("/v1/satellites")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.header("www-authenticate"),
        Some("Bearer realm=\"astrea-sda-api\"")
    );
}

// ── Errors ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn unknown_route_is_a_json_404() {
    let app = create_router(SatelliteRepository::new(None).await);
    let reply = send(&app, get_request("/no-such-route")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.json()["status"], 404);
    assert!(reply.json()["error"].is_string());
}

#[tokio::test]
async fn docs_do_not_depend_on_another_host() {
    let app = create_router(SatelliteRepository::new(None).await);

    let docs = send(&app, get_request("/docs")).await;
    assert_eq!(docs.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(docs.header("location"), Some("/swagger-ui/"));

    let page = send(&app, get_request("/swagger-ui/")).await;
    assert_eq!(page.status, StatusCode::OK);
    let html = String::from_utf8_lossy(&page.body).to_lowercase();
    assert!(!html.contains("http://"), "{html}");
    assert!(!html.contains("https://"), "{html}");
}

#[tokio::test]
async fn oversized_body_is_refused_with_413() {
    let mut config = config();
    config.max_body_bytes = 1024;
    let app = app_with(&config).await;

    let padding = "x".repeat(4096);
    let request = Request::post("/v1/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(format!(
            r#"{{"email":"a@b.example","password":"{padding}"}}"#
        )))
        .unwrap();
    assert_eq!(
        send(&app, request).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn slow_request_is_cut_off_with_504() {
    let mut config = config();
    config.request_timeout = Duration::from_millis(50);
    let slow = Router::new().route(
        "/slow",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "done"
        }),
    );
    let app = http::harden(slow, &config).unwrap();

    let started = std::time::Instant::now();
    let reply = send(&app, get_request("/slow")).await;
    assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(reply.json()["status"], 504);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn handler_panic_is_a_500_that_says_nothing_about_the_panic() {
    async fn explode() -> &'static str {
        panic!("secret detail from the handler")
    }
    let app = http::harden(Router::new().route("/explode", get(explode)), &config()).unwrap();

    let reply = send(&app, get_request("/explode")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.json()["status"], 500);
    assert!(!String::from_utf8_lossy(&reply.body).contains("secret detail"));
    // The server keeps answering afterwards.
    assert_eq!(
        send(&app, get_request("/explode")).await.status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

// ── CORS ────────────────────────────────────────────────────────────────────

const CONSOLE: &str = "https://console.example";

fn from_origin(method: Method, origin: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method(method.clone())
        .uri("/health")
        .header(header::ORIGIN, origin);
    if method == Method::OPTIONS {
        request = request
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization");
    }
    request.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn same_origin_policy_grants_no_origin_anything() {
    let mut config = config();
    config.cors = CorsPolicy::SameOrigin;
    let app = app_with(&config).await;

    let reply = send(&app, from_origin(Method::GET, CONSOLE)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("access-control-allow-origin"), None);
}

#[tokio::test]
async fn listed_origin_is_allowed_and_others_are_not() {
    let mut config = config();
    config.cors = CorsPolicy::Origins(vec![CONSOLE.to_string()]);
    let app = app_with(&config).await;

    let listed = send(&app, from_origin(Method::GET, CONSOLE)).await;
    assert_eq!(listed.header("access-control-allow-origin"), Some(CONSOLE));
    assert_eq!(listed.header("access-control-allow-credentials"), None);

    let preflight = send(&app, from_origin(Method::OPTIONS, CONSOLE)).await;
    assert_eq!(preflight.status, StatusCode::OK);
    assert_eq!(
        preflight.header("access-control-allow-origin"),
        Some(CONSOLE)
    );
    let methods = preflight.header("access-control-allow-methods").unwrap();
    assert!(methods.contains("POST"), "{methods}");
    assert!(!methods.contains("PUT"), "{methods}");

    let other = send(&app, from_origin(Method::GET, "https://elsewhere.example")).await;
    assert_eq!(other.header("access-control-allow-origin"), None);
}

#[tokio::test]
async fn an_origin_that_cannot_be_a_header_value_stops_the_build() {
    let mut config = config();
    config.cors = CorsPolicy::Origins(vec!["https://bad\norigin".to_string()]);
    assert!(http::harden(Router::new(), &config).is_err());
}
