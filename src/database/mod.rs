use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};

/// Create the PostgreSQL connection pool and verify the database answers.
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        // Give up after 5s instead of hanging if the database is unreachable.
        .acquire_timeout(Duration::from_secs(5))
        .connect(database_url)
        .await?;

    // Startup check: run a trivial query to prove the connection really works.
    sqlx::query("SELECT 1").execute(&pool).await?;

    Ok(pool)
}
