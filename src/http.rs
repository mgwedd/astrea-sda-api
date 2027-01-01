//! What every route gets regardless of what it does: probes, request ids, a time and size
//! budget, panic containment, CORS and response security headers.

use crate::auth::provider::AuthProvider;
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
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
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
/// A burst of probes reuses one answer, so it cannot take a database connection per call.
const READINESS_REUSE: Duration = Duration::from_secs(1);
/// `POST /v1/pipelines/sync` may fetch several feeds. The ordinary request budget is too short.
const SYNC_TIMEOUT: Duration = Duration::from_secs(300);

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
pub(crate) async fn ready(State(probes): State<ProbeState>) -> Response {
    let ready = probes.check().await;
    let body = Json(HealthStatus {
        status: if ready { "ready" } else { "unavailable" },
    });
    if ready {
        body.into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, body).into_response()
    }
}

#[derive(Clone)]
pub(crate) struct ProbeState {
    repo: SatelliteRepository,
    accounts: Option<Arc<dyn AuthProvider>>,
    /// One check at a time, and a short memory of its result.
    gate: Arc<Mutex<ProbeCache>>,
}

struct ProbeCache {
    verdict: Option<(Instant, bool)>,
}

impl ProbeState {
    async fn check(&self) -> bool {
        let mut gate = self.gate.lock().await;
        if let Some((at, ok)) = gate.verdict {
            if at.elapsed() < READINESS_REUSE {
                return ok;
            }
        }
        let ok = self.ping().await;
        gate.verdict = Some((Instant::now(), ok));
        ok
    }

    async fn ping(&self) -> bool {
        let storage = tokio::time::timeout(READINESS_TIMEOUT, self.repo.provider.ping()).await;
        if let Err(failure) = match storage {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("no answer within {}s", READINESS_TIMEOUT.as_secs())),
        } {
            tracing::warn!(%failure, "readiness check failed");
            return false;
        }
        if let Some(accounts) = &self.accounts {
            let accounts = tokio::time::timeout(READINESS_TIMEOUT, accounts.ping()).await;
            if let Err(failure) = match accounts {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(format!(
                    "account store gave no answer within {}s",
                    READINESS_TIMEOUT.as_secs()
                )),
            } {
                tracing::warn!(%failure, "account store readiness check failed");
                return false;
            }
        }
        true
    }
}

fn probe_state(repo: SatelliteRepository, accounts: Option<Arc<dyn AuthProvider>>) -> ProbeState {
    ProbeState {
        repo,
        accounts,
        gate: Arc::new(Mutex::new(ProbeCache { verdict: None })),
    }
}

/// `/health` and `/ready`. Unauthenticated and not rate limited: probes come from the platform.
/// Repeated calls within a second share one storage round trip.
pub fn probes(repo: SatelliteRepository) -> Router {
    probes_with_accounts(repo, None)
}

/// As [`probes`], and `/ready` also requires the account store to answer.
pub fn probes_with_accounts(
    repo: SatelliteRepository,
    accounts: Option<Arc<dyn AuthProvider>>,
) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .with_state(probe_state(repo, accounts))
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
            .expose_headers([
                header::RETRY_AFTER,
                HeaderName::from_static("ratelimit-limit"),
                HeaderName::from_static("ratelimit-remaining"),
                HeaderName::from_static("x-ratelimit-algorithm"),
                HeaderName::from_static("x-request-id"),
            ])
            .max_age(Duration::from_secs(600)),
    ))
}

async fn enforce_timeout(State(limit): State<Duration>, request: Request, next: Next) -> Response {
    let limit =
        if request.method() == Method::POST && request.uri().path().ends_with("/pipelines/sync") {
            limit.max(SYNC_TIMEOUT)
        } else {
            limit
        };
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
        // This host only. `includeSubDomains` would force HTTPS on every name under it for a year.
        .layer(default_header(
            header::STRICT_TRANSPORT_SECURITY,
            "max-age=31536000",
        ))
        .layer(PropagateRequestIdLayer::new(request_id.clone()))
        // The path only: query strings carry observer coordinates.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &Request| {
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
                })
                .on_response(
                    |response: &Response, latency: Duration, _span: &tracing::Span| {
                        tracing::info!(
                            status = response.status().as_u16(),
                            latency_ms = latency.as_millis() as u64,
                            "request completed"
                        );
                    },
                ),
        )
        .layer(SetRequestIdLayer::new(request_id, MakeRequestUuid))
        .layer(axum::middleware::from_fn(sanitize_request_id))
        .layer(axum::middleware::from_fn(normalize_client_errors)))
}

/// Keeps a caller-supplied request id only when it is a short token. Anything else is dropped,
/// and the next layer mints a UUID, so a caller cannot forge or flood the correlation id.
async fn sanitize_request_id(mut request: Request, next: Next) -> Response {
    let acceptable = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let bytes = value.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 64
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        });
    if !acceptable {
        request.headers_mut().remove("x-request-id");
    }
    next.run(request).await
}

/// Extractor failures are plain text. Every error this API returns is the JSON `ErrorResponse`,
/// and a 401 names the scheme.
async fn normalize_client_errors(request: Request, next: Next) -> Response {
    let response = next.run(request).await;
    let (mut parts, body) = response.into_parts();
    if parts.status == StatusCode::UNAUTHORIZED
        && !parts.headers.contains_key(header::WWW_AUTHENTICATE)
    {
        parts.headers.insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"astrea-sda-api\""),
        );
    }
    if !parts.status.is_client_error() && !parts.status.is_server_error() {
        return Response::from_parts(parts, body);
    }
    let is_json = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("json"));
    if is_json {
        return Response::from_parts(parts, body);
    }
    let status = parts.status;
    let bytes = axum::body::to_bytes(body, 8 * 1024)
        .await
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    let error = if text.is_empty() {
        status
            .canonical_reason()
            .unwrap_or("Request failed")
            .to_string()
    } else {
        text.chars().take(300).collect()
    };
    let rebuilt = (
        status,
        Json(ErrorResponse {
            error,
            status: status.as_u16(),
        }),
    )
        .into_response();
    let (mut rebuilt_parts, rebuilt_body) = rebuilt.into_parts();
    let content_type = rebuilt_parts.headers.remove(header::CONTENT_TYPE);
    let content_length = rebuilt_parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CONTENT_TYPE);
    parts.headers.remove(header::CONTENT_LENGTH);
    if let Some(value) = content_type {
        parts.headers.insert(header::CONTENT_TYPE, value);
    }
    if let Some(value) = content_length {
        parts.headers.insert(header::CONTENT_LENGTH, value);
    }
    Response::from_parts(parts, rebuilt_body)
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
