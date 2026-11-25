mod api;
mod auth;
mod cli;
mod config;
mod crypto;
mod database;
mod error;
mod marketplace;
mod state;

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::{config::AppConfig, state::AppState};

#[tokio::main]
async fn main() {
    // Load variables from a local .env file if one exists (ignored if missing).
    dotenvy::dotenv().ok();

    // 1. Load configuration.
    let config = AppConfig::from_env();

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
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("failed to build HTTP client");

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

    // 4. Bundle everything handlers need into AppState.
    let state = AppState {
        config: Arc::new(config),
        http_client,
        db_pool,
    };

    // 5. Build the router and attach the shared state.
    //    Everything under /api requires the caller's user ID and secret.
    let app = Router::new()
        .route("/health", get(health_check))
        .nest("/api", api::router(state.clone()))
        // Educational extractor demos.
        .route("/demo/query", get(demo_query))
        .route("/demo/orders/{order_id}", get(demo_path))
        .route("/demo/orders", post(demo_json))
        .with_state(state);

    let listener = TcpListener::bind(&addr)
        .await
        .expect("failed to bind address");

    tracing::info!("marketplace-middleware listening on {addr}");

    axum::serve(listener, app).await.expect("server error");
}

// Handler for GET /health: reports that the service is up.
async fn health_check() -> Json<Value> {
    Json(json!({ "status": "running" }))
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
