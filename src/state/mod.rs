use std::sync::Arc;

use sea_orm::DatabaseConnection;
use sqlx::PgPool;

use crate::config::AppConfig;

/// Shared data every handler can access through `State<AppState>`.
///
/// Axum clones this once per request, so every field must be cheap to clone:
/// `Arc<AppConfig>` only bumps a reference count, while `reqwest::Client`,
/// `PgPool` and `DatabaseConnection` already wrap their pools in an `Arc`.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<AppConfig>,
    pub http_client: reqwest::Client,
    /// The pool, for the few statements written as SQL.
    pub db_pool: PgPool,
    /// The same pool, typed: queries through `entities`.
    pub db: DatabaseConnection,
}

impl AppState {
    pub fn new(config: Arc<AppConfig>, http_client: reqwest::Client, db_pool: PgPool) -> Self {
        let db = crate::database::orm(&db_pool);
        Self {
            config,
            http_client,
            db_pool,
            db,
        }
    }
}
