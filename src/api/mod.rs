//! The HTTP API called by the Frappe app. One module per endpoint.
//!
//! Every route here sits behind `auth::require_auth`, so a handler only runs
//! for a caller whose user ID and secret were verified.

pub mod get_orders_by_date_range;
pub mod get_orders_by_order_id;
pub mod sellers;
pub mod shopify_connection;
pub mod stock;

use axum::{
    Router, middleware,
    routing::{get, post},
};

use crate::{auth, limits, marketplace::Source, state::AppState};

/// The `source` field of an answer.
fn source(source: Source) -> &'static str {
    match source {
        Source::Sandbox => "sandbox",
        Source::Live => "live",
    }
}

/// A sentence for the person reading the answer in Frappe.
fn message(source: Source) -> &'static str {
    match source {
        Source::Sandbox => {
            "Secret verified. Fetched from the marketplace's SANDBOX: these are mock orders, \
             and the requested dates are ignored."
        }
        Source::Live => "Secret verified. Fetched from the marketplace.",
    }
}

/// Routes mounted under `/api`.
pub fn router(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/info", get(crate::api_info))
        .route("/orders", get(get_orders_by_date_range::handler))
        .route("/orders/{order_id}", get(get_orders_by_order_id::handler))
        .route("/shopify/connect", post(shopify_connection::connect))
        .route("/shopify/status", get(shopify_connection::status))
        .route("/sellers", get(sellers::list))
        .route("/stock", get(stock::handler))
        // Run in this order: the caller is identified, then counted against
        // their per-minute allowance, then given a deadline.
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            limits::deadline,
        ))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            limits::per_user,
        ))
        .route_layer(middleware::from_fn_with_state(state, auth::require_auth))
}

/// The name of a view, as answers report it.
pub fn view_name(view: crate::marketplace::summary::View) -> &'static str {
    match view {
        crate::marketplace::summary::View::Summary => "summary",
        crate::marketplace::summary::View::Full => "full",
    }
}
