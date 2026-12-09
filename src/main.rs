mod api;
mod auth;
mod cli;
mod config;
mod crypto;
mod database;
mod error;
mod marketplace;
mod schema;
mod state;

use std::{future::Future, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch};

use crate::{config::AppConfig, state::AppState};

#[tokio::main]
async fn main() {
    // Load variables from a local .env file if one exists (ignored if missing).
    dotenvy::dotenv().ok();

    // 1. Load configuration.
    let config = Arc::new(AppConfig::from_env());

    // With arguments, run a terminal command (see `cli`) and exit instead of
    // starting the server.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if cli::run(&config, &args).await {
        return;
    }

    // Print log output to the terminal.
    tracing_subscriber::fmt::init();
    let addr = format!("{}:{}", config.server_host, config.server_port);

    // 2. Build the one HTTP client the whole app will share.
    let http_client = marketplace::http::client().expect("failed to build HTTP client");

    // 3. Open the database pool; stop startup if the database is unreachable.
    let db_pool = match database::connect(&config.database_url).await {
        Ok(pool) => {
            tracing::info!("connected to database");
            pool
        }
        Err(err) => {
            tracing::error!("failed to connect to database: {err}");
            std::process::exit(1);
        }
    };

    // Like Frappe: tell, do not act. The schema changes only with `migrate`.
    match schema::pending(&db_pool).await {
        Ok(models) if !models.is_empty() => {
            let names: Vec<&str> = models.iter().map(|(name, _, _)| name.as_str()).collect();
            tracing::warn!(
                "the database is behind the models ({}); run: marketplace-middleware migrate",
                names.join(", ")
            );
        }
        Ok(_) => {}
        Err(err) => tracing::warn!("could not compare the database with the models: {err}"),
    }

    let (shutdown_tx, _shutdown_rx) = watch::channel(false);

    // Keep a raw log of marketplace requests and answers, if enabled.
    let cleanup_handle = if config.marketplace_log_days > 0 {
        marketplace::request_log::enable(db_pool.clone());
        Some(marketplace::request_log::clean_up_every_hour(
            db_pool.clone(),
            config.marketplace_log_days,
            shutdown_tx.subscribe(),
        ))
    } else {
        None
    };

    // 4. Bundle everything handlers need into AppState.
    let state = AppState {
        config,
        http_client,
        db_pool: db_pool.clone(),
    };

    // 5. Build the router and attach the shared state.
    //    Everything under /api requires the caller's user ID and secret.
    let mut app = Router::new()
        .route("/health", get(health_check))
        .route("/ready", get(readiness_check))
        .nest("/api", api::router(state.clone()))
        // Shopify OAuth: the App URL and the redirect URL. Not under /api,
        // because Shopify and the seller's browser call them.
        .merge(marketplace::shopify::oauth::router());
    if state.config.shopify_mock {
        tracing::warn!("SHOPIFY_MOCK is on: Shopify calls go to the built-in mock, not to Shopify");
        let shopify_app = state.config.shopify_app.as_ref().expect("set in mock mode");
        app = app.nest(
            "/mock/shopify",
            marketplace::shopify::mock::router(
                &shopify_app.client_secret,
                &shopify_app.redirect_url,
            ),
        );
    }
    let app = app
        // Educational extractor demos.
        .route("/demo/query", get(demo_query))
        .route("/demo/orders/{order_id}", get(demo_path))
        .route("/demo/orders", post(demo_json))
        .with_state(state);

    let listener = TcpListener::bind(&addr)
        .await
        .expect("failed to bind address");

    tracing::info!("marketplace-middleware listening on {addr}");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");

    let _ = shutdown_tx.send(true);
    if let Some(handle) = cleanup_handle {
        match tokio::time::timeout(Duration::from_secs(5), handle).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!("marketplace request log clean-up task failed: {err}")
            }
            Err(_) => {
                tracing::warn!("timed out waiting for marketplace request log clean-up task")
            }
        }
    }
    db_pool.close().await;
    tracing::info!("shutdown complete");
}

const READY_TIMEOUT: Duration = Duration::from_secs(3);

// Wait for Ctrl+C (SIGINT) or SIGTERM (on Unix) to start graceful shutdown.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::error!("failed to install Ctrl+C handler: {err}");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!("failed to install SIGTERM handler: {err}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received SIGINT (Ctrl+C), starting graceful shutdown"),
        _ = terminate => tracing::info!("received SIGTERM, starting graceful shutdown"),
    }
}

// Handler for GET /health: reports that the service is up, which build is
// running, and which build of the frontend files is on disk (see xtask).
async fn health_check() -> Json<Value> {
    let assets_version = tokio::fs::read_to_string("frontend/dist/version.txt")
        .await
        .ok()
        .map(|version| version.trim().to_string());
    Json(json!({
        "status": "running",
        "version": env!("APP_VERSION"),
        "assets_version": assets_version,
    }))
}

// Handler for GET /ready: checks that the database responds within 3 seconds.
async fn readiness_check(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    readiness_response(
        async {
            sqlx::query("SELECT 1")
                .execute(&state.db_pool)
                .await
                .map(|_| ())
        },
        READY_TIMEOUT,
    )
    .await
}

async fn readiness_response<F, E>(probe: F, timeout: Duration) -> (StatusCode, Json<Value>)
where
    F: Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    match tokio::time::timeout(timeout, probe).await {
        Ok(Ok(())) => (
            StatusCode::OK,
            Json(json!({
                "status": "ready",
                "version": env!("APP_VERSION"),
            })),
        ),
        Ok(Err(err)) => {
            tracing::warn!("readiness check failed: {err}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "not_ready",
                    "error": "database unavailable",
                })),
            )
        }
        Err(_) => {
            tracing::warn!("readiness check timed out after {}s", timeout.as_secs());
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "status": "not_ready",
                    "error": "database unavailable",
                })),
            )
        }
    }
}

// Handler for GET /api/info: reads app name and environment from shared state.
async fn api_info(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "app_name": state.config.app_name,
        "environment": state.config.environment
    }))
}

// Shape of the query string for GET /demo/query?marketplace=...&from_date=...
#[derive(Deserialize, Serialize)]
struct OrderQuery {
    marketplace: String,
    from_date: String,
}

// Query extractor: parses the URL query string into an OrderQuery.
async fn demo_query(Query(params): Query<OrderQuery>) -> Json<OrderQuery> {
    Json(params)
}

// Path extractor: takes the {order_id} segment of the URL.
async fn demo_path(Path(order_id): Path<String>) -> Json<Value> {
    Json(json!({ "order_id": order_id }))
}

// Shape of the JSON body for POST /demo/orders.
#[derive(Deserialize, Serialize)]
struct NewOrder {
    marketplace: String,
    order_id: String,
}

// Json extractor: parses the request body into a NewOrder.
async fn demo_json(Json(order): Json<NewOrder>) -> Json<NewOrder> {
    Json(order)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readiness_returns_200_when_database_responds() {
        let (status, Json(body)) =
            readiness_response(async { Ok::<(), &str>(()) }, Duration::from_secs(3)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            json!({
                "status": "ready",
                "version": env!("APP_VERSION"),
            })
        );
    }

    #[tokio::test]
    async fn readiness_returns_503_without_leaking_database_error() {
        let raw_error = "password authentication failed for user secret_db_user";
        let (status, Json(body)) =
            readiness_response(async { Err::<(), &str>(raw_error) }, Duration::from_secs(3)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({
                "status": "not_ready",
                "error": "database unavailable",
            })
        );
        assert!(!body.to_string().contains("secret_db_user"));
    }

    #[tokio::test]
    async fn readiness_returns_503_on_timeout() {
        let (status, Json(body)) = readiness_response(
            std::future::pending::<Result<(), &str>>(),
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({
                "status": "not_ready",
                "error": "database unavailable",
            })
        );
    }
}
