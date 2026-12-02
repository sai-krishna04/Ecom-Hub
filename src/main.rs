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

    // Keep a raw log of marketplace requests and answers, if enabled.
    if config.marketplace_log_days > 0 {
        marketplace::request_log::enable(db_pool.clone());
        marketplace::request_log::clean_up_every_hour(db_pool.clone(), config.marketplace_log_days);
    }

    // 4. Bundle everything handlers need into AppState.
    let state = AppState {
        config,
        http_client,
        db_pool,
    };

    // 5. Build the router and attach the shared state.
    //    Everything under /api requires the caller's user ID and secret.
    let mut app = Router::new()
        .route("/health", get(health_check))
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

    axum::serve(listener, app).await.expect("server error");
}

// Handler for GET /health: reports that the service is up, which build is
// running, and which build of the frontend files is on disk (see xtask).
async fn health_check() -> Json<Value> {
    let assets_version = std::fs::read_to_string("frontend/dist/version.txt")
        .ok()
        .map(|version| version.trim().to_string());
    Json(json!({
        "status": "running",
        "version": env!("APP_VERSION"),
        "assets_version": assets_version,
    }))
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
