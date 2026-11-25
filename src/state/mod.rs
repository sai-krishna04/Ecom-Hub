use std::sync::Arc;

use sqlx::PgPool;

use crate::config::AppConfig;

/// Shared data every handler can access through `State<AppState>`.
///
/// Axum clones this once per request, so every field must be cheap to clone:
/// `Arc<AppConfig>` only bumps a reference count, while `reqwest::Client`
/// and `PgPool` already wrap their connection pools in an `Arc` internally.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    // Not read yet; the marketplace adapters will use it in a later step.
    #[allow(dead_code)]
    pub http_client: reqwest::Client,
    // Not read yet; repositories/queries will use it in a later step.
    #[allow(dead_code)]
    pub db_pool: PgPool,
}
