//! End-to-end tests: the whole router against a real database (emptied
//! first; run only with TEST_DATABASE_URL) and stand-in Amazon and Flipkart
//! servers on this machine.
//!
//! Covered: authentication, organizations kept apart, choosing among several
//! seller accounts, the date-range limit, renewing a refused token (Amazon
//! 403, Flipkart 401), Flipkart shipments seen twice counted once, returns
//! marking their lines, and a failed invoice call becoming a warning.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Request, StatusCode},
    routing::{get, post},
};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    auth,
    config::AppConfig,
    crypto::{Aad, Keyring},
    database::{
        self,
        tests::{DB_LOCK, fresh_database},
    },
    entities::{amazon_cred, flipkart_cred, organizations},
    state::AppState,
};

// ---------------------------------------------------------------------------
// The stand-in marketplaces
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Calls {
    amazon_tokens: Arc<AtomicUsize>,
    flipkart_tokens: Arc<AtomicUsize>,
    flipkart_searches: Arc<AtomicUsize>,
}

const REVOKED: &str = "Atza|revoked";
const STALE: &str = "flipkart-stale";

async fn amazon_token(State(calls): State<Calls>) -> Json<Value> {
    let n = calls.amazon_tokens.fetch_add(1, Ordering::SeqCst) + 1;
    Json(json!({ "access_token": format!("Atza|fresh-{n}"), "expires_in": 3600 }))
}

async fn amazon_orders(headers: HeaderMap) -> (StatusCode, Json<Value>) {
    let token = headers
        .get("x-amz-access-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if token == REVOKED {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "errors": [{ "code": "Unauthorized", "message": "Access denied" }] })),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "orders": [{
            "orderId": "402-0000001-0000001",
            "createdTime": "2026-11-20T10:00:00Z",
            "lastUpdatedTime": "2026-11-21T10:00:00Z",
            "fulfillment": { "fulfillmentStatus": "SHIPPED" },
            "orderItems": [],
        }] })),
    )
}

async fn flipkart_token(State(calls): State<Calls>) -> Json<Value> {
    let n = calls.flipkart_tokens.fetch_add(1, Ordering::SeqCst) + 1;
    Json(json!({ "access_token": format!("flipkart-fresh-{n}"), "expires_in": 3600 }))
}

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string()
}

fn flipkart_shipment() -> Value {
    json!({
        "shipmentId": "S1",
        "orderItems": [
            { "orderItemId": "OI1", "orderId": "OD1", "status": "DELIVERED", "quantity": 1,
              "orderDate": "2026-11-20T10:00:00.000+05:30",
              "priceComponents": { "sellingPrice": 500, "customerPrice": 500, "totalPrice": 500 } },
            { "orderItemId": "OI2", "orderId": "OD1", "status": "DELIVERED", "quantity": 1,
              "orderDate": "2026-11-20T10:00:00.000+05:30",
              "priceComponents": { "sellingPrice": 300, "customerPrice": 300, "totalPrice": 300 } }
        ]
    })
}

/// Every search answers with the same shipment: as if it changed state
/// between searches. It must still be counted once.
async fn flipkart_filter(
    State(calls): State<Calls>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if bearer(&headers) == STALE {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid_token" })),
        );
    }
    calls.flipkart_searches.fetch_add(1, Ordering::SeqCst);
    (
        StatusCode::OK,
        Json(json!({ "shipments": [flipkart_shipment()], "hasMore": false })),
    )
}

async fn flipkart_details(Path(ids): Path<String>) -> Json<Value> {
    let shipments: Vec<Value> = ids
        .split(',')
        .map(|id| json!({ "shipmentId": id, "deliveryAddress": { "city": "Chennai" } }))
        .collect();
    Json(json!({ "shipments": shipments }))
}

/// The invoice call fails: the answer must carry a warning, not fail.
async fn flipkart_invoices() -> StatusCode {
    StatusCode::SERVICE_UNAVAILABLE
}

async fn flipkart_returns() -> Json<Value> {
    Json(json!({ "hasMore": false, "returnItems": [
        { "orderItemId": "OI2", "orderId": "OD1", "returnId": "R1", "status": "COMPLETED",
          "type": "customer_return", "quantity": 1 }
    ] }))
}

/// Start the stand-ins; their base address.
async fn stand_ins(calls: Calls) -> String {
    let app = Router::new()
        .route("/amazon/token", post(amazon_token))
        .route("/amazon/orders/2026-01-01/orders", get(amazon_orders))
        .route("/flipkart/oauth-service/oauth/token", get(flipkart_token))
        .route(
            "/flipkart/sellers/v3/shipments/filter/",
            post(flipkart_filter),
        )
        .route(
            "/flipkart/sellers/v3/shipments/{ids}",
            get(flipkart_details),
        )
        .route(
            "/flipkart/sellers/v3/shipments/{ids}/invoices",
            get(flipkart_invoices),
        )
        .route("/flipkart/sellers/v2/returns", get(flipkart_returns))
        .with_state(calls);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

// ---------------------------------------------------------------------------
// The server under test
// ---------------------------------------------------------------------------

fn config(url: &str, stand_ins: &str) -> AppConfig {
    AppConfig {
        app_name: "test".to_string(),
        environment: "development".to_string(),
        server_host: "127.0.0.1".to_string(),
        server_port: 0,
        database_url: url.to_string(),
        keyring: Keyring::new([7; 32], Vec::new()),
        amazon_sandbox: false,
        amazon_token_url: format!("{stand_ins}/amazon/token"),
        amazon_api_url: Some(format!("{stand_ins}/amazon")),
        flipkart_api_url: format!("{stand_ins}/flipkart"),
        shopify_api_url: None,
        shopify_app: None,
        shopify_mock: false,
        shopify_mock_url: None,
        marketplace_log_days: 0,
        database_max_connections: 5,
        database_statement_timeout: Duration::from_secs(15),
        request_deadline: Duration::from_secs(25),
        max_concurrent_requests: 16,
        rate_limit_per_minute: 1000,
    }
}

struct World {
    state: AppState,
    calls: Calls,
}

/// A migrated, empty database and the server's state, or None (skipped).
async fn world() -> Option<World> {
    let url = fresh_database().await?;
    let calls = Calls::default();
    let base = stand_ins(calls.clone()).await;
    let config = Arc::new(config(&url, &base));
    database::migrate(&url, &config.keyring, false)
        .await
        .unwrap();
    let pool = database::connect(&url).await.unwrap();
    let state = AppState::new(
        config,
        crate::marketplace::http::client(false).unwrap(),
        pool,
    );
    Some(World { state, calls })
}

/// One user with a fresh secret in the named organization.
async fn user(world: &World, email: &str, org: &str) -> (String, String, String) {
    let issued = auth::issue_secret(&world.state.db, email, Some("Tester"), Some(org))
        .await
        .unwrap();
    (issued.user_id, issued.secret, issued.org_id)
}

async fn new_id(world: &World, prefix: &str, sequence: &str) -> String {
    let row = world
        .state
        .db
        .query_one_raw(sea_orm::Statement::from_string(
            world.state.db.get_database_backend(),
            format!("SELECT make_id('{prefix}', nextval('{sequence}')) AS id"),
        ))
        .await
        .unwrap()
        .unwrap();
    row.try_get::<String>("", "id").unwrap()
}

/// An Amazon seller account; `cached` is a stored access token.
async fn amazon_account(world: &World, org_id: &str, seller: &str, cached: Option<&str>) {
    let id = new_id(world, "a", "amazon_cred_id_seq").await;
    let keys = &world.state.config.keyring;
    let aad = |column| Aad::new(org_id, "amazon_cred", &id, column);
    amazon_cred::ActiveModel {
        id: Set(id.clone()),
        org_id: Set(org_id.to_string()),
        user_id: Set(None),
        seller_id: Set(seller.to_string()),
        region: Set("eu".to_string()),
        amazon_marketplace_ids: Set(vec!["A21TJRUUN4KGV".to_string()]),
        client_id: Set("client".to_string()),
        client_secret_enc: Set(keys.seal("secret", aad("client_secret_enc")).unwrap()),
        refresh_token_enc: Set(keys.seal("Atzr|refresh", aad("refresh_token_enc")).unwrap()),
        access_token_enc: Set(cached.map(|t| keys.seal(t, aad("access_token_enc")).unwrap())),
        access_token_expires_at: Set(
            cached.map(|_| chrono::Utc::now() + chrono::Duration::hours(1))
        ),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(&world.state.db)
    .await
    .unwrap();
}

async fn flipkart_account(world: &World, org_id: &str, cached: Option<&str>) {
    let id = new_id(world, "f", "flipkart_cred_id_seq").await;
    let keys = &world.state.config.keyring;
    let aad = |column| Aad::new(org_id, "flipkart_cred", &id, column);
    flipkart_cred::ActiveModel {
        id: Set(id.clone()),
        org_id: Set(org_id.to_string()),
        user_id: Set(None),
        seller_id: Set("fk-seller".to_string()),
        app_id: Set("app".to_string()),
        app_secret_enc: Set(keys.seal("app-secret", aad("app_secret_enc")).unwrap()),
        access_token_enc: Set(cached.map(|t| keys.seal(t, aad("access_token_enc")).unwrap())),
        access_token_expires_at: Set(
            cached.map(|_| chrono::Utc::now() + chrono::Duration::hours(1))
        ),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(&world.state.db)
    .await
    .unwrap();
}

/// GET through the whole router; the status and the JSON answer.
async fn get_json(world: &World, path: &str, user: Option<(&str, &str)>) -> (StatusCode, Value) {
    let mut request = Request::get(path);
    if let Some((user_id, secret)) = user {
        request = request
            .header("x-user-id", user_id)
            .header("authorization", format!("Bearer {secret}"));
    }
    let response = crate::router(world.state.clone())
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 10 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_a_valid_secret_of_an_active_user_and_organization_gets_in() {
    let _guard = DB_LOCK.lock().await;
    let Some(world) = world().await else { return };
    let (user_id, secret, org_id) = user(&world, "a@example.com", "Org A").await;

    let path = "/api/sellers";
    assert_eq!(
        get_json(&world, path, None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_json(&world, path, Some((&user_id, "wrong"))).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_json(&world, path, Some(("u-999", &secret))).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = get_json(&world, path, Some((&user_id, &secret))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["org_id"], org_id);

    // A new secret replaces the old one.
    let (_, newer, _) = user(&world, "a@example.com", "Org A").await;
    assert_eq!(
        get_json(&world, path, Some((&user_id, &secret))).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get_json(&world, path, Some((&user_id, &newer))).await.0,
        StatusCode::OK
    );

    // Turning the organization off locks its users out.
    organizations::ActiveModel {
        id: Set(org_id.clone()),
        is_active: Set(false),
        ..Default::default()
    }
    .update(&world.state.db)
    .await
    .unwrap();
    let (status, body) = get_json(&world, path, Some((&user_id, &newer))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["code"], "unauthorized");

    // A user cannot be moved into another organization by a new secret.
    assert!(
        auth::issue_secret(&world.state.db, "a@example.com", None, Some("Org B"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn organizations_see_only_their_own_sellers_and_choose_among_them() {
    let _guard = DB_LOCK.lock().await;
    let Some(world) = world().await else { return };
    let (a_user, a_secret, a_org) = user(&world, "a@example.com", "Org A").await;
    let (b_user, b_secret, _) = user(&world, "b@example.com", "Org B").await;
    amazon_account(&world, &a_org, "SELLER1", None).await;
    amazon_account(&world, &a_org, "SELLER2", None).await;
    let a = Some((a_user.as_str(), a_secret.as_str()));
    let b = Some((b_user.as_str(), b_secret.as_str()));

    let (_, sellers) = get_json(&world, "/api/sellers", a).await;
    assert_eq!(sellers["count"], 2);
    let (_, none) = get_json(&world, "/api/sellers", b).await;
    assert_eq!(none["count"], 0);

    let range = "/api/orders?marketplace=amazon&from_date=2026-11-20&to_date=2026-11-21";
    // Two accounts and none named: refused, naming both.
    let (status, body) = get_json(&world, range, a).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body["error"].as_str().unwrap();
    assert!(
        message.contains("SELLER1") && message.contains("SELLER2"),
        "{message}"
    );

    // Named: fetched from that account.
    let (status, body) = get_json(&world, &format!("{range}&seller_id=SELLER2"), a).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["seller_id"], "SELLER2");
    assert_eq!(body["org_id"], a_org);
    assert_eq!(body["count"], 1);

    // Another organization cannot reach them, even by naming one.
    let (status, body) = get_json(&world, &format!("{range}&seller_id=SELLER1"), b).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_connected");

    // 60 days counting both ends is the most one request may ask for.
    let sixty =
        "/api/orders?marketplace=amazon&from_date=2026-10-01&to_date=2026-11-29&seller_id=SELLER1";
    assert_eq!(get_json(&world, sixty, a).await.0, StatusCode::OK);
    let sixty_one =
        "/api/orders?marketplace=amazon&from_date=2026-10-01&to_date=2026-11-30&seller_id=SELLER1";
    assert_eq!(
        get_json(&world, sixty_one, a).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn a_refused_amazon_token_is_replaced_once() {
    let _guard = DB_LOCK.lock().await;
    let Some(world) = world().await else { return };
    let (user_id, secret, org_id) = user(&world, "a@example.com", "Org A").await;
    amazon_account(&world, &org_id, "SELLER1", Some(REVOKED)).await;

    let path = "/api/orders?marketplace=amazon&from_date=2026-11-20&to_date=2026-11-21";
    let (status, body) = get_json(&world, path, Some((&user_id, &secret))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["count"], 1);
    assert_eq!(world.calls.amazon_tokens.load(Ordering::SeqCst), 1);

    // The new token was stored, sealed to its row: the next request uses it.
    let (status, _) = get_json(&world, path, Some((&user_id, &secret))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(world.calls.amazon_tokens.load(Ordering::SeqCst), 1);
    let row = amazon_cred::Entity::find()
        .one(&world.state.db)
        .await
        .unwrap()
        .unwrap();
    let stored = world
        .state
        .config
        .keyring
        .open(
            row.access_token_enc.as_ref().unwrap(),
            Aad::new(&org_id, "amazon_cred", &row.id, "access_token_enc"),
        )
        .unwrap();
    assert_eq!(stored, "Atza|fresh-1");
}

#[tokio::test]
async fn flipkart_counts_shipments_once_marks_returns_and_warns_of_gaps() {
    let _guard = DB_LOCK.lock().await;
    let Some(world) = world().await else { return };
    let (user_id, secret, org_id) = user(&world, "a@example.com", "Org A").await;
    flipkart_account(&world, &org_id, Some(STALE)).await;

    let path = "/api/orders?marketplace=flipkart&from_date=2026-11-20&to_date=2026-11-21&view=full";
    let (status, body) = get_json(&world, path, Some((&user_id, &secret))).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The 401 on the stale token led to one new token.
    assert_eq!(world.calls.flipkart_tokens.load(Ordering::SeqCst), 1);
    // Every search answered with the same shipment: one order.
    assert!(world.calls.flipkart_searches.load(Ordering::SeqCst) > 1);
    assert_eq!(body["count"], 1, "{body}");
    let order = &body["orders"][0];
    assert_eq!(order["order_id"], "OD1");
    assert_eq!(order["items"].as_array().unwrap().len(), 2);
    // OI2 came back: its line says so.
    let returned = order["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["item_id"] == "OI2" || item["line_id"] == "OI2")
        .cloned()
        .unwrap_or_else(|| order["items"][1].clone());
    assert_eq!(
        returned["status"]
            .as_str()
            .map(str::to_lowercase)
            .as_deref(),
        Some("returned"),
        "{order}"
    );
    // The details arrived; the invoices did not, and the answer says so.
    assert_eq!(body["complete"], true);
    let warnings = body["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("invoices")),
        "{warnings:?}"
    );
}
