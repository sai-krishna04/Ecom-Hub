mod api;
#[cfg(test)]
mod app_tests;
mod auth;
mod cli;
mod config;
mod crypto;
mod database;
mod entities;
mod error;
mod limits;
mod marketplace;
mod state;

use std::{future::Future, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderName, Request, StatusCode},
    middleware,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch};
use tower::limit::ConcurrencyLimitLayer;
use tower_http::{
    limit::RequestBodyLimitLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    timeout::TimeoutLayer,
    trace::TraceLayer,
};
use tracing_subscriber::EnvFilter;

use crate::{config::AppConfig, state::AppState};

/// The header carrying each request's ID: taken from the caller if sent,
/// otherwise made up, and sent back on the answer and logged with it.
const REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

#[tokio::main]
async fn main() {
    // Load variables from a local .env file if one exists (ignored if missing).
    dotenvy::dotenv().ok();

    // Log lines go to the terminal; RUST_LOG picks what is shown, for
    // example RUST_LOG=info,marketplace_middleware=debug. Default: info.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    // With arguments, run a terminal command (see `cli`) and exit instead of
    // starting the server. `help` works without any configuration.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.is_empty() {
        cli::run(&args).await;
        return;
    }

    // 1. Load configuration; a missing or wrong setting stops startup with
    //    a sentence naming it.
    let config = match AppConfig::from_env() {
        Ok(config) => Arc::new(config),
        Err(problem) => {
            tracing::error!("configuration: {problem}");
            std::process::exit(1);
        }
    };
    let addr = format!("{}:{}", config.server_host, config.server_port);

    // Settings meant for development refuse to start a production server.
    let problems = config.production_problems();
    if !problems.is_empty() {
        for problem in &problems {
            tracing::error!("APP_ENV=production, but {problem}");
        }
        std::process::exit(1);
    }

    // 2. Build the one HTTP client the whole app will share.
    let http_client =
        marketplace::http::client(config.is_production()).expect("failed to build HTTP client");

    // 3. Open the database pool; stop startup if the database is unreachable.
    let db_pool = match database::connect_with(
        &config.database_url,
        config.database_max_connections,
        config.database_statement_timeout,
    )
    .await
    {
        Ok(pool) => {
            tracing::info!("connected to database");
            pool
        }
        Err(err) => {
            tracing::error!("failed to connect to database: {err}");
            std::process::exit(1);
        }
    };

    // The schema changes only with `migrate` (run by the deploy before the
    // new binary starts); a database behind the code refuses to serve.
    match database::pending(&db_pool).await {
        Ok(pending) if !pending.is_empty() => {
            let names: Vec<String> = pending
                .iter()
                .map(|(version, name)| format!("{version:04}_{name}"))
                .collect();
            tracing::error!(
                "the database is behind the code ({}); run: marketplace-middleware migrate",
                names.join(", ")
            );
            std::process::exit(1);
        }
        Ok(_) => {}
        Err(err) => tracing::warn!("could not compare the database with the migrations: {err}"),
    }

    // 4. Bundle everything handlers need into AppState.
    let state = AppState::new(config, http_client, db_pool);

    // Keep a raw log of marketplace requests and answers, if enabled. The
    // hourly clean-up stops when the server shuts down.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cleanup = (state.config.marketplace_log_days > 0).then(|| {
        marketplace::request_log::enable(state.db.clone());
        marketplace::request_log::clean_up_every_hour(
            state.db_pool.clone(),
            state.config.marketplace_log_days,
            shutdown_rx,
        )
    });

    let app = router(state.clone());

    let listener = TcpListener::bind(&addr)
        .await
        .expect("failed to bind address");

    tracing::info!(
        "marketplace-middleware {} listening on {addr}",
        env!("APP_VERSION")
    );

    // On Ctrl+C or SIGTERM (systemd stop, a deploy): stop taking new
    // requests and let the ones in progress finish (a Shopify token refresh
    // runs as its own task and completes too), then write the last rows of
    // the request log.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .expect("server error");
    marketplace::request_log::flush().await;
    let _ = shutdown_tx.send(true);
    if let Some(handle) = cleanup {
        match tokio::time::timeout(Duration::from_secs(5), handle).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::warn!("the request log clean-up task failed: {err}"),
            Err(_) => tracing::warn!("timed out waiting for the request log clean-up task"),
        }
    }
    state.db_pool.close().await;
    tracing::info!("stopped");
}

/// Every route, with the layers that apply to all of them.
fn router(state: AppState) -> Router {
    // Everything under /api requires the caller's user ID and secret.
    let mut app =
        Router::new()
            .route("/health", get(health_check))
            .route("/ready", get(ready_check))
            .nest("/api", api::router(state.clone()))
            // Shopify OAuth: the App URL and the redirect URL. Not under /api,
            // because Shopify and the seller's browser call them; limited per IP.
            .merge(marketplace::shopify::oauth::router().route_layer(
                middleware::from_fn_with_state(state.clone(), limits::per_ip),
            ));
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
    // Educational extractor demos: only outside production.
    if !state.config.is_production() {
        app = app
            .route("/demo/query", get(demo_query))
            .route("/demo/orders/{order_id}", get(demo_path))
            .route("/demo/orders", post(demo_json));
    }
    // A hard stop a little after the request deadline, for anything that
    // ignores it; the marketplace work itself ends at the deadline.
    let hard_timeout = state.config.request_deadline + Duration::from_secs(5);
    let at_once = state.config.max_concurrent_requests;
    app.with_state(state)
        // Applied bottom-up: the request ID is set first, so every later
        // layer and the log line for the request carry it.
        .layer(RequestBodyLimitLayer::new(1024 * 1024))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            hard_timeout,
        ))
        .layer(ConcurrencyLimitLayer::new(at_once))
        .layer(PropagateRequestIdLayer::new(REQUEST_ID))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<_>| {
                let id = request
                    .headers()
                    .get(REQUEST_ID)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("-");
                // The path only: a query can carry a shop or an order ID.
                tracing::info_span!(
                    "request",
                    id = %id,
                    method = %request.method(),
                    path = %request.uri().path(),
                )
            }),
        )
        .layer(SetRequestIdLayer::new(REQUEST_ID, MakeRequestUuid))
}

/// Resolves on Ctrl+C, or on SIGTERM where there is one.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutting down: finishing the requests in progress");
}

// Handler for GET /ready: 200 once the database answers, 503 if not. For a
// deploy script or a load balancer to wait on.
async fn ready_check(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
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

/// How long /ready waits for the database before answering 503.
const READY_TIMEOUT: Duration = Duration::from_secs(3);

/// 200 when the probe succeeds within `timeout`, else 503. The database's
/// own error is logged, never sent (it can name the database user).
async fn readiness_response<F, E>(probe: F, timeout: Duration) -> (StatusCode, Json<Value>)
where
    F: Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    let ready = match tokio::time::timeout(timeout, probe).await {
        Ok(Ok(())) => true,
        Ok(Err(err)) => {
            tracing::warn!("readiness check failed: {err}");
            false
        }
        Err(_) => {
            tracing::warn!("readiness check timed out after {}s", timeout.as_secs());
            false
        }
    };
    if ready {
        (
            StatusCode::OK,
            Json(json!({
                "status": "ready",
                "ready": true,
                "database": true,
                "version": env!("APP_VERSION"),
            })),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "ready": false,
                "database": false,
                "error": "database unavailable",
            })),
        )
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
mod ready_tests {
    use super::*;

    #[tokio::test]
    async fn readiness_returns_200_when_database_responds() {
        let (status, Json(body)) =
            readiness_response(async { Ok::<(), &str>(()) }, Duration::from_secs(3)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ready");
        assert_eq!(body["version"], env!("APP_VERSION"));
    }

    #[tokio::test]
    async fn readiness_returns_503_without_leaking_database_error() {
        let raw_error = "password authentication failed for user secret_db_user";
        let (status, Json(body)) =
            readiness_response(async { Err::<(), &str>(raw_error) }, Duration::from_secs(3)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "not_ready");
        assert_eq!(body["error"], "database unavailable");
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
        assert_eq!(body["status"], "not_ready");
    }
}
