//! A stand-in for Shopify, for working without real API credentials.
//!
//! It answers the three Shopify calls this app makes, with fixed mock data:
//!
//! ```text
//! GET  /{shop}/admin/oauth/authorize           approves at once and sends the
//!                                              browser back to our callback
//! POST /{shop}/admin/oauth/access_token        code exchange, refresh,
//!                                              client credentials
//! POST /{shop}/admin/api/{version}/graphql.json  the orders in mock_orders.json
//! ```
//!
//! With `SHOPIFY_MOCK=true` the server mounts it at `/mock/shopify` and talks
//! to it instead of Shopify, so connecting a store and fetching orders can be
//! tried end to end. The tests start the same router on a spare port.
//!
//! Simplifications: requested dates are ignored (every search returns the
//! same three orders), and a page holds two orders so that paging happens.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Form, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use super::oauth;

/// The authorization code the mock hands out and accepts.
pub const CODE: &str = "mock-code";

const PAGE_SIZE: usize = 2;

/// The mock orders, as Shopify's GraphQL API would return them.
pub fn orders() -> Vec<Value> {
    serde_json::from_str(include_str!("mock_orders.json")).expect("mock_orders.json is valid")
}

/// What the mock signs with and where it may send the browser back.
#[derive(Clone)]
struct Settings {
    client_secret: Arc<str>,
    redirect_url: Arc<str>,
}

/// `client_secret` signs the callback, as Shopify does with the app's secret;
/// in mock mode the server uses a fixed mock-only secret (see `config`), so
/// nothing the mock signs is valid once the mock is off. The browser is only
/// ever sent back to `redirect_url`.
pub fn router<S: Clone + Send + Sync + 'static>(
    client_secret: &str,
    redirect_url: &str,
) -> Router<S> {
    Router::new()
        .route("/{shop}/admin/oauth/authorize", get(authorize))
        .route("/{shop}/admin/oauth/access_token", post(token))
        .route("/{shop}/admin/api/{version}/graphql.json", post(graphql))
        .with_state(Settings {
            client_secret: client_secret.into(),
            redirect_url: redirect_url.into(),
        })
}

async fn authorize(
    State(settings): State<Settings>,
    Path(shop): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    let (Some(redirect_uri), Some(state)) = (query.get("redirect_uri"), query.get("state")) else {
        return (
            StatusCode::BAD_REQUEST,
            "redirect_uri and state are required",
        )
            .into_response();
    };
    if **redirect_uri != *settings.redirect_url {
        return (StatusCode::BAD_REQUEST, "redirect_uri is not the app's").into_response();
    }
    let Ok(shop) = oauth::checked_shop(&shop) else {
        return (StatusCode::BAD_REQUEST, "not a Shopify domain").into_response();
    };

    let mut params = BTreeMap::from([
        ("code".to_string(), CODE.to_string()),
        ("shop".to_string(), shop),
        ("state".to_string(), state.clone()),
        (
            "timestamp".to_string(),
            chrono::Utc::now().timestamp().to_string(),
        ),
    ]);
    let hmac = oauth::sign(&settings.client_secret, &params);
    params.insert("hmac".to_string(), hmac);

    match reqwest::Url::parse_with_params(redirect_uri, &params) {
        Ok(url) => Redirect::to(url.as_str()).into_response(),
        Err(_) => (StatusCode::BAD_REQUEST, "redirect_uri is not a URL").into_response(),
    }
}

async fn token(Form(form): Form<BTreeMap<String, String>>) -> Response {
    let field = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
    if field("client_id").is_empty() || field("client_secret").is_empty() {
        return error(StatusCode::BAD_REQUEST, "invalid_client");
    }

    let expiring = || {
        Json(json!({
            "access_token": format!("shpat_mock_{}", random()),
            "scope": "read_orders",
            "expires_in": 3600,
            "refresh_token": format!("shprt_mock_{}", random()),
            "refresh_token_expires_in": 7776000,
        }))
        .into_response()
    };

    match field("grant_type") {
        "client_credentials" => Json(json!({
            "access_token": format!("shpat_mock_{}", random()),
            "scope": "read_orders",
            "expires_in": 86399,
        }))
        .into_response(),
        // Any other refresh token counts as expired, as Shopify answers it.
        "refresh_token" if field("refresh_token").starts_with("shprt_mock_") => expiring(),
        "refresh_token" => error(StatusCode::UNAUTHORIZED, "invalid_request"),
        "" if field("code") == CODE && field("expiring") == "1" => expiring(),
        "" if field("code") == CODE => Json(json!({
            "access_token": "shpat_mock_permanent",
            "scope": "read_orders",
        }))
        .into_response(),
        _ => error(StatusCode::BAD_REQUEST, "invalid_request"),
    }
}

async fn graphql(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let token = headers
        .get("x-shopify-access-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !token.starts_with("shpat_mock_") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "errors": "[API] Invalid API key or access token (unrecognized login or wrong password)"
            })),
        )
            .into_response();
    }

    // A store whose app is not approved for protected customer data.
    let query = body["query"].as_str().unwrap_or_default();
    let refused = (token.ends_with("_no_address") && query.contains("shippingAddress"))
        || (token.ends_with("_no_name") && query.contains("billingAddress"));
    if refused {
        return Json(json!({
            "errors": [{
                "message": "This app is not approved to access protected customer data.",
                "path": ["orders", "nodes", 0, "shippingAddress"],
                "extensions": { "code": "ACCESS_DENIED" }
            }],
            "data": null
        }))
        .into_response();
    }

    let search = body["variables"]["search"].as_str().unwrap_or_default();
    let mut found = orders();
    if let Some(number) = search.strip_prefix("name:") {
        let number = number.trim_matches('"');
        found.retain(|order| order["name"].as_str() == Some(&format!("#{number}")));
    }

    // The cursor is simply the position of the next order.
    let start = body["variables"]["after"]
        .as_str()
        .and_then(|after| after.parse::<usize>().ok())
        .unwrap_or(0)
        .min(found.len());
    let end = (start + PAGE_SIZE).min(found.len());
    Json(json!({
        "data": { "orders": {
            "nodes": &found[start..end],
            "pageInfo": { "hasNextPage": end < found.len(), "endCursor": end.to_string() },
        } }
    }))
    .into_response()
}

fn error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

fn random() -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("random bytes");
    hex::encode(bytes)
}

/// The redirect URL the test mock accepts.
#[cfg(test)]
pub const TEST_REDIRECT: &str = "https://oms.example/auth/shopify/callback";

/// Start the mock on a spare local port; returns the address to use as a
/// shop's API base.
#[cfg(test)]
pub async fn spawn(client_secret: &str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app: Router = router(client_secret, TEST_REDIRECT);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/mock-store.myshopify.com")
}
