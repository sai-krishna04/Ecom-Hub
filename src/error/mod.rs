use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Every error an API handler can return. Rendered as `{"error": "..."}`.
#[derive(Debug)]
pub enum ApiError {
    /// Missing or wrong credentials. Deliberately carries no detail, so a
    /// caller cannot tell an unknown user from a wrong secret.
    Unauthorized,
    BadRequest(String),
    /// The request failed a signature or state check.
    Forbidden(String),
    /// The user has no stored credentials for the requested marketplace.
    NotConnected(String),
    /// A feature needs server settings that are not set.
    NotConfigured(String),
    /// The marketplace's own API failed or refused the request.
    Upstream(String),
    /// Something failed on our side; the cause is logged, not sent.
    Internal,
}

impl ApiError {
    /// The HTTP status and the message sent to the caller.
    pub fn parts(self) -> (StatusCode, String) {
        match self {
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_string()),
            ApiError::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            ApiError::Forbidden(message) => (StatusCode::FORBIDDEN, message),
            ApiError::NotConnected(message) => (StatusCode::NOT_FOUND, message),
            ApiError::NotConfigured(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
            ApiError::Upstream(message) => (StatusCode::BAD_GATEWAY, message),
            ApiError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_string(),
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = self.parts();
        (status, Json(json!({ "error": message }))).into_response()
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!("database error: {err}");
        ApiError::Internal
    }
}
