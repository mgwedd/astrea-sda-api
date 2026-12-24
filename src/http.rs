//! What every route gets regardless of what it does: probes, request ids, a time and size
//! budget, panic containment, CORS and response security headers.

use crate::config::{CorsPolicy, ServerConfig};
use crate::error::{AppError, ErrorResponse};
use crate::repository::SatelliteRepository;
use axum::{
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderName, HeaderValue, Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Serialize;
use std::any::Any;
use std::time::Duration;
use tower_http::{
    catch_panic::CatchPanicLayer,
    cors::{AllowOrigin, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    set_header::SetResponseHeaderLayer,
    trace::TraceLayer,
};
use utoipa::ToSchema;

/// How long `/ready` waits for storage before reporting it unavailable.
const READINESS_TIMEOUT: Duration = Duration::from_secs(2);

/// For everything without a policy of its own (the viewer sets a stricter one): same-origin
/// scripts and styles only, which is what the bundled Swagger UI needs, and no framing.
const DEFAULT_CSP: &str = "default-src 'self'; img-src 'self' data:; \
style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'self'; \
frame-ancestors 'none'";

#[derive(Serialize, ToSchema)]
pub struct HealthStatus {
    /// `ok`, `ready` or `unavailable`.
    pub status: &'static str,
}

/// Liveness: the process is up and serving. Says nothing about its dependencies.
#[utoipa::path(
    get,
    path = "/health",
    tag = "Operations",
    responses((status = 200, description = "The process is serving requests", body = HealthStatus))
)]
pub async fn health() -> Json<HealthStatus> {
    Json(HealthStatus { status: "ok" })
}

/// Readiness: storage answered a round trip just now. Route traffic here only on 200.
#[utoipa::path(
    get,
    path = "/ready",
    tag = "Operations",
    responses(
        (status = 200, description = "Storage is reachable", body = HealthStatus),
        (status = 503, description = "Storage did not answer; do not route traffic", body = HealthStatus)
    )
)]
pub async fn ready(State(repo): State<SatelliteRepository>) -> Response {
    let failure = match tokio::time::timeout(READINESS_TIMEOUT, repo.provider.ping()).await {
        Ok(Ok(())) => return Json(HealthStatus { status: "ready" }).into_response(),
        Ok(Err(e)) => e.to_string(),
        Err(_) => format!("no answer within {}s", READINESS_TIMEOUT.as_secs()),
    };
    tracing::warn!(%failure, "readiness check failed");
    let body = Json(HealthStatus {
        status: "unavailable",
    });
    (StatusCode::SERVICE_UNAVAILABLE, body).into_response()
}

/// `/health` and `/ready`. Unauthenticated and not rate limited: probes come from the platform.
pub fn probes(repo: SatelliteRepository) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .with_state(repo)
}

fn cors_layer(policy: &CorsPolicy) -> Result<Option<CorsLayer>, String> {
    let origins = match policy {
        CorsPolicy::SameOrigin => return Ok(None),
        CorsPolicy::Any => AllowOrigin::any(),
        CorsPolicy::Origins(origins) => AllowOrigin::list(
            origins
                .iter()
                .map(|o| {
                    HeaderValue::from_str(o).map_err(|_| {
                        format!("CORS_ALLOWED_ORIGINS entry {o:?} is not a valid origin")
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };
    // Bearer tokens travel in a header, so credentials (cookies) are never allowed.
    Ok(Some(
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods([Method::GET, Method::POST, Method::PATCH, Method::DELETE])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
            .max_age(Duration::from_secs(600)),
    ))
}

async fn enforce_timeout(State(limit): State<Duration>, request: Request, next: Next) -> Response {
    match tokio::time::timeout(limit, next.run(request)).await {
        Ok(response) => response,
        // Dropping the handler also cancels any compute job it was waiting for.
        Err(_) => AppError::GatewayTimeout(format!(
            "The request did not finish within {}s",
            limit.as_secs()
        ))
        .into_response(),
    }
}

fn panic_response(panic: Box<dyn Any + Send + 'static>) -> Response {
    let detail = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic payload");
    AppError::InternalServerError(format!("request handler panicked: {detail}")).into_response()
}

fn default_header(name: HeaderName, value: &'static str) -> SetResponseHeaderLayer<HeaderValue> {
    SetResponseHeaderLayer::if_not_present(name, HeaderValue::from_static(value))
}

/// Unknown paths answer in the same JSON shape as every other error.
async fn not_found() -> Response {
    let status = StatusCode::NOT_FOUND;
    let body = Json(ErrorResponse {
        error: "No such route".to_string(),
        status: status.as_u16(),
    });
    (status, body).into_response()
}

/// Wraps the whole application. Listed innermost first; the last layer sees a request first.
pub fn harden(router: Router, config: &ServerConfig) -> Result<Router, String> {
    let request_id = HeaderName::from_static("x-request-id");
    let mut router = router
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(config.max_body_bytes))
        .layer(axum::middleware::from_fn_with_state(
            config.request_timeout,
            enforce_timeout,
        ))
        .layer(CatchPanicLayer::custom(panic_response));
    if let Some(cors) = cors_layer(&config.cors)? {
        router = router.layer(cors);
    }
    Ok(router
        .layer(default_header(header::CONTENT_SECURITY_POLICY, DEFAULT_CSP))
        .layer(default_header(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(default_header(header::X_FRAME_OPTIONS, "DENY"))
        .layer(default_header(header::REFERRER_POLICY, "no-referrer"))
        // Browsers ignore this over plain HTTP, so it is safe behind any TLS terminator.
        .layer(default_header(
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=31536000; includeSubDomains",
        ))
        .layer(PropagateRequestIdLayer::new(request_id.clone()))
        // The path only: query strings carry observer coordinates.
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request| {
                let id = request
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                tracing::info_span!(
                    "request",
                    method = %request.method(),
                    path = %request.uri().path(),
                    request_id = %id,
                )
            }),
        )
        .layer(SetRequestIdLayer::new(request_id, MakeRequestUuid)))
}

/// Resolves on SIGTERM or Ctrl-C.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
