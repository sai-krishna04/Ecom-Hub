use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Every error an API handler can return. Rendered as
/// `{"error": "<sentence for a person>", "code": "<stable word for a program>"}`.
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
    /// Too many requests from this caller; try again later.
    RateLimited,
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
            ApiError::RateLimited => (
                StatusCode::TOO_MANY_REQUESTS,
                "too many requests; try again in a minute".to_string(),
            ),
            ApiError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_string(),
            ),
        }
    }

    /// A stable word naming the kind of error, for programs (the message
    /// is for people and may change).
    pub fn code(&self) -> &'static str {
        match self {
            ApiError::Unauthorized => "unauthorized",
            ApiError::BadRequest(_) => "bad_request",
            ApiError::Forbidden(_) => "forbidden",
            ApiError::NotConnected(_) => "not_connected",
            ApiError::NotConfigured(_) => "not_configured",
            ApiError::Upstream(_) => "marketplace_error",
            ApiError::RateLimited => "rate_limited",
            ApiError::Internal => "internal",
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = self.code();
        let (status, message) = self.parts();
        (status, Json(json!({ "error": message, "code": code }))).into_response()
    }
}

impl From<sea_orm::DbErr> for ApiError {
    fn from(err: sea_orm::DbErr) -> Self {
        tracing::error!("database error: {err}");
        ApiError::Internal
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        tracing::error!("database error: {err}");
        ApiError::Internal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn errors_carry_a_status_a_message_and_a_code() {
        let response = ApiError::NotConnected("amazon is not connected".into()).into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["code"], "not_connected");
        assert_eq!(body["error"], "amazon is not connected");

        // Internal errors never carry their cause.
        let (status, message) = ApiError::Internal.parts();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(message, "internal server error");
        assert_eq!(
            ApiError::RateLimited.parts().0,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}
