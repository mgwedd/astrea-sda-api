use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;
use utoipa::{
    openapi::{self, RefOr},
    IntoResponses, ToSchema,
};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ErrorResponse {
    pub error: String,
    pub status: u16,
}

#[derive(Error, Debug, Clone)]
pub enum AppError {
    #[error("Satellite not found")]
    NotFound,

    #[error("Invalid request input: {0}")]
    BadRequest(String),

    #[error("SGP4 calculation error: {0}")]
    Sgp4Error(String),

    /// The request is well formed but costs more than the service will compute.
    #[error("{0}")]
    LimitExceeded(String),

    /// The detail is for the server log only; clients get a generic message.
    #[error("Internal server error: {0}")]
    InternalServerError(String),

    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    #[error("Forbidden: {0}")]
    Forbidden(String),

    #[error("Too Many Requests: {0}")]
    TooManyRequests(String),

    #[error("Service unavailable: {0}")]
    ServiceUnavailable(String),

    #[error("Gateway timeout: {0}")]
    GatewayTimeout(String),

    /// The upstream the API called (a discovery feed) failed. The detail is for the log.
    #[error("Bad gateway: {0}")]
    BadGateway(String),
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, error_message) = match &self {
            AppError::NotFound => (StatusCode::NOT_FOUND, self.to_string()),
            AppError::BadRequest(ref msg) => (StatusCode::BAD_REQUEST, msg.clone()),
            AppError::Sgp4Error(ref msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg.clone()),
            AppError::LimitExceeded(ref msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg.clone()),
            AppError::InternalServerError(ref detail) => {
                let correlation_id = Uuid::new_v4();
                tracing::error!(%correlation_id, %detail, "Internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Internal server error (correlation id: {correlation_id})"),
                )
            }
            AppError::Unauthorized(ref msg) => (StatusCode::UNAUTHORIZED, msg.clone()),
            AppError::Forbidden(ref msg) => (StatusCode::FORBIDDEN, msg.clone()),
            AppError::TooManyRequests(ref msg) => (StatusCode::TOO_MANY_REQUESTS, msg.clone()),
            AppError::ServiceUnavailable(ref msg) => (StatusCode::SERVICE_UNAVAILABLE, msg.clone()),
            AppError::GatewayTimeout(ref msg) => (StatusCode::GATEWAY_TIMEOUT, msg.clone()),
            AppError::BadGateway(ref detail) => {
                tracing::error!(%detail, "upstream request failed");
                (
                    StatusCode::BAD_GATEWAY,
                    "The upstream service is unavailable".into(),
                )
            }
        };

        let body = Json(ErrorResponse {
            error: error_message,
            status: status.as_u16(),
        });
        let mut response = (status, body).into_response();
        // Callers need a time, not only the status, before they try again. Most jobs finish
        // well inside `compute::JOB_TIMEOUT`, so this is when a slot is likely to be free.
        let retry_after = match &self {
            AppError::TooManyRequests(msg) if msg == "User quota exceeded" => Some(1),
            AppError::ServiceUnavailable(msg) if msg == "Compute capacity full" => Some(5),
            _ => None,
        };
        if let Some(seconds) = retry_after {
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&seconds.to_string()).expect("a small integer"),
            );
        }
        response
    }
}

/// OpenAPI descriptions of the errors any viewer route can return besides 401 and 404.
fn documented(errors: &[(&str, &str)]) -> BTreeMap<String, RefOr<openapi::Response>> {
    errors
        .iter()
        .map(|(status, description)| {
            let content = openapi::ContentBuilder::new()
                .schema(openapi::Ref::from_schema_name("ErrorResponse"))
                .build();
            let response = openapi::ResponseBuilder::new()
                .description(*description)
                .content("application/json", content)
                .build();
            (status.to_string(), RefOr::T(response))
        })
        .collect()
}

const REQUEST_ERRORS: [(&str, &str); 2] = [
    ("400", "Malformed, unknown or out-of-range parameter"),
    ("403", "Forbidden - Insufficient role permissions"),
];

/// Errors of routes that only validate and authorise.
pub struct RequestErrors;

impl IntoResponses for RequestErrors {
    fn responses() -> BTreeMap<String, RefOr<openapi::Response>> {
        documented(&REQUEST_ERRORS)
    }
}

/// Errors of routes that run a job on the compute engine.
pub struct ComputeErrors;

impl IntoResponses for ComputeErrors {
    fn responses() -> BTreeMap<String, RefOr<openapi::Response>> {
        let mut responses = documented(&REQUEST_ERRORS);
        responses.append(&mut documented(&[
            ("422", "Orbit cannot be propagated, or the request exceeds the compute cost limit"),
            ("429", "Per-user concurrent compute quota exceeded (COMPUTE_JOB_QUOTA_BY_ROLE, capped at the lane size); Retry-After is 1s, and the job must finish before another is admitted"),
            ("500", "Internal error; the message carries a correlation id"),
            ("503", "No compute slot freed within the queue wait; Retry-After is 5s"),
            ("504", "Computation exceeded the 25 s limit"),
        ]));
        responses
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn internal_error_detail_is_logged_and_never_sent_to_the_client() {
        const DETAIL: &str = "relation \"satellites\" does not exist";
        let log = Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let response = tracing::subscriber::with_default(subscriber, || {
            AppError::InternalServerError(DETAIL.into()).into_response()
        });

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: ErrorResponse = serde_json::from_slice(&body).unwrap();
        assert!(!body.error.contains("satellites"), "{}", body.error);

        let id = body
            .error
            .split("correlation id: ")
            .nth(1)
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap();
        assert!(Uuid::parse_str(id).is_ok(), "{id}");
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("ERROR"), "{log}");
        assert!(log.contains(id), "{log}");
        assert!(log.contains("does not exist"), "{log}");
    }
}
