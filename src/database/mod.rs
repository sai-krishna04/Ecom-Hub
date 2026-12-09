use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};

/// Create the PostgreSQL connection pool and verify the database answers.
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    connect_with(database_url, 5).await
}

/// The server's pool: `max` connections (DATABASE_MAX_CONNECTIONS, default
/// 20), so the request log and many sellers' fetches do not crowd out the
/// API's own checks. Idle connections are closed after 10 minutes and none
/// lives longer than 30, so a restarted database is picked up cleanly.
pub async fn connect_with(database_url: &str, max: u32) -> Result<PgPool, sqlx::Error> {
    let pool = PgPoolOptions::new()
        .max_connections(max)
        .idle_timeout(Duration::from_secs(600))
        .max_lifetime(Duration::from_secs(1800))
        // Give up after 5s instead of hanging if the database is unreachable.
        .acquire_timeout(Duration::from_secs(5))
        .connect(database_url)
        .await?;

    // Startup check: run a trivial query to prove the connection really works.
    sqlx::query("SELECT 1").execute(&pool).await?;

    Ok(pool)
}
