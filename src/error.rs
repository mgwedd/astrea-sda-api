use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use utoipa::ToSchema;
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
        };

        let body = Json(ErrorResponse {
            error: error_message,
            status: status.as_u16(),
        });

        (status, body).into_response()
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
