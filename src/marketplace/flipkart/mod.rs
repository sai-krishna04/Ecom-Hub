//! Flipkart orders, through the Flipkart Marketplace Seller API v3.
//!
//! Flipkart's order API works on shipments: one shipment holds one or more
//! order items, and each order item carries its order ID and order date.
//!
//! ```text
//! Access token (valid for weeks), from the seller's app ID and app secret:
//!   GET https://api.flipkart.net/oauth-service/oauth/token
//!       ?grant_type=client_credentials&scope=Seller_Api
//!       with HTTP Basic auth  appId:appSecret
//!   sent on every call as  Authorization: Bearer <token>
//!
//! By date range:  POST /sellers/v3/shipments/filter/
//!   { "filter": { "type": ..., "states": [...], "orderDate": { "from", "to" } },
//!     "pagination": { "pageSize": 20 } }
//!   -> { "shipments": [ ... ], "hasMore": true, "nextPageUrl": "..." }
//!   The filter type is mandatory, so one date range takes several searches
//!   (see `searches`).
//!
//! By order ID:    GET /sellers/v3/shipments?orderIds={orderId}
//!   -> { "shipments": [ ... ] }
//! ```

use chrono::NaiveDate;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;

use super::{OrderList, OrderLookup, Source, day_end, day_start, not_connected, send, upstream};
use crate::{crypto, error::ApiError, state::AppState};

const NAME: &str = "flipkart";

/// Flipkart returns at most 20 shipments per page.
const PAGE_SIZE: u32 = 20;

/// Upper limit of API calls for one date-range request (1000 shipments).
const MAX_PAGES: usize = 50;

// ---------------------------------------------------------------------------
// The two fetches
// ---------------------------------------------------------------------------

pub async fn orders_by_date_range(
    state: &AppState,
    user_id: &str,
    from_date: NaiveDate,
    to_date: NaiveDate,
) -> Result<OrderList, ApiError> {
    let Some(account) = load_account(state, user_id).await? else {
        return Err(not_connected(NAME));
    };

    let token = access_token(state, &account).await?;
    // The Flipkart API address, https://api.flipkart.net (see `config`).
    let base = &state.config.flipkart_api_url;
    let mut list = OrderList {
        orders: Vec::new(),
        source: Source::Live,
        complete: true,
    };
    let mut pages_left = MAX_PAGES;

    for filter in searches(from_date, to_date) {
        // First page of this search.
        let mut request = state
            .http_client
            .post(format!("{base}/sellers/v3/shipments/filter/"))
            .bearer_auth(&token)
            .json(&json!({ "filter": filter, "pagination": { "pageSize": PAGE_SIZE } }));

        loop {
            if pages_left == 0 {
                list.complete = false;
                return Ok(list);
            }
            pages_left -= 1;

            let (status, body) = send(NAME, request).await?;
            if status != StatusCode::OK {
                return Err(api_error(state, &account, status, &body).await);
            }
            if let Some(shipments) = body["shipments"].as_array() {
                list.orders.extend(shipments.iter().cloned());
            }

            // Following pages: GET the address Flipkart hands back.
            let next_page = body["nextPageUrl"].as_str().filter(|url| !url.is_empty());
            match next_page {
                Some(next_page) if body["hasMore"].as_bool() == Some(true) => {
                    let url = next_page_url(base, next_page)?;
                    request = state.http_client.get(url).bearer_auth(&token);
                }
                _ => break,
            }
        }
    }

    Ok(list)
}

pub async fn order_by_id(
    state: &AppState,
    user_id: &str,
    order_id: &str,
) -> Result<OrderLookup, ApiError> {
    let Some(account) = load_account(state, user_id).await? else {
        return Err(not_connected(NAME));
    };

    let token = access_token(state, &account).await?;
    let base = &state.config.flipkart_api_url;
    let request = state
        .http_client
        .get(format!("{base}/sellers/v3/shipments"))
        .bearer_auth(&token)
        .query(&[("orderIds", order_id)]);

    let (status, body) = send(NAME, request).await?;
    match status {
        StatusCode::OK => {
            let shipments = body["shipments"].as_array().cloned().unwrap_or_default();
            Ok(OrderLookup {
                order: as_order(order_id, shipments),
                source: Source::Live,
            })
        }
        StatusCode::NOT_FOUND => Ok(OrderLookup {
            order: None,
            source: Source::Live,
        }),
        _ => Err(api_error(state, &account, status, &body).await),
    }
}

/// An order is the list of its shipments; no shipments means no such order.
fn as_order(order_id: &str, shipments: Vec<Value>) -> Option<Value> {
    (!shipments.is_empty()).then(|| json!({ "orderId": order_id, "shipments": shipments }))
}

/// The filters that together cover every shipment ordered in the date range.
/// Flipkart requires a `type` on each search and, for some types, a further
/// split, so one date range needs six searches.
fn searches(from_date: NaiveDate, to_date: NaiveDate) -> Vec<Value> {
    // Flipkart reads these as ISO date-times; the +05:30 offset is explicit.
    let order_date = json!({
        "from": day_start(from_date).to_rfc3339(),
        "to": day_end(to_date).to_rfc3339(),
    });

    let mut filters = vec![json!({
        "type": "preDispatch",
        "states": ["APPROVED", "PACKING_IN_PROGRESS", "PACKED", "FORM_FAILED", "READY_TO_DISPATCH"],
        "orderDate": order_date,
    })];
    // Dispatched shipments must be asked for separately per shipment type.
    for shipment_type in ["NORMAL", "SELF"] {
        filters.push(json!({
            "type": "postDispatch",
            "states": ["SHIPPED", "DELIVERED", "PICKUP_COMPLETE"],
            "shipmentTypes": [shipment_type],
            "orderDate": order_date,
        }));
    }
    // Cancelled shipments must be asked for separately per kind of cancellation.
    for cancellation in [
        "marketplaceCancellation",
        "sellerCancellation",
        "buyerCancellation",
    ] {
        filters.push(json!({
            "type": "cancelled",
            "states": ["CANCELLED"],
            "cancellationType": cancellation,
            "orderDate": order_date,
        }));
    }
    filters
}

/// The full address of the next page. Flipkart may send a path or a full URL;
/// either way the request only ever goes to the Flipkart API host, because it
/// carries the access token.
fn next_page_url(base: &str, next_page: &str) -> Result<String, ApiError> {
    if next_page.starts_with("http") {
        return if next_page.starts_with(&format!("{base}/")) {
            Ok(next_page.to_string())
        } else {
            Err(upstream(
                NAME,
                "the next page points to an unexpected address",
            ))
        };
    }
    let path = next_page.trim_start_matches('/');
    if path.starts_with("sellers/") {
        Ok(format!("{base}/{path}"))
    } else {
        Ok(format!("{base}/sellers/{path}"))
    }
}

// ---------------------------------------------------------------------------
// Credentials and access token
// ---------------------------------------------------------------------------

/// One row of `flipkart_cred`, with the secrets decrypted.
struct Account {
    id: String,
    app_id: String,
    app_secret: String,
    /// The stored access token, if it is still valid for a while.
    access_token: Option<String>,
}

/// The user's active Flipkart account, or `None` if none is connected.
async fn load_account(state: &AppState, user_id: &str) -> Result<Option<Account>, ApiError> {
    let row = sqlx::query(
        "SELECT id, app_id, app_secret_enc,
                -- Only hand back a token that will not expire mid-request.
                CASE WHEN access_token_expires_at > now() + interval '5 minutes'
                     THEN access_token_enc END AS access_token_enc
           FROM flipkart_cred
          WHERE user_id = $1 AND is_active",
    )
    .bind(user_id)
    .fetch_optional(&state.db_pool)
    .await?;
    let Some(row) = row else { return Ok(None) };

    let key = &state.config.credential_key;
    let access_token = match row.try_get::<Option<Vec<u8>>, _>("access_token_enc")? {
        Some(stored) => Some(crypto::decrypt(key, &stored)?),
        None => None,
    };
    Ok(Some(Account {
        id: row.try_get("id")?,
        app_id: row.try_get("app_id")?,
        app_secret: crypto::decrypt(key, &row.try_get::<Vec<u8>, _>("app_secret_enc")?)?,
        access_token,
    }))
}

/// The stored access token if it is still valid; otherwise a new one from
/// Flipkart, which is then stored (encrypted) for the next requests.
async fn access_token(state: &AppState, account: &Account) -> Result<String, ApiError> {
    if let Some(token) = &account.access_token {
        return Ok(token.clone());
    }

    let base = &state.config.flipkart_api_url;
    let request = state
        .http_client
        .get(format!("{base}/oauth-service/oauth/token"))
        .basic_auth(&account.app_id, Some(&account.app_secret))
        .query(&[
            ("grant_type", "client_credentials"),
            ("scope", "Seller_Api"),
        ]);
    let (status, body) = send(NAME, request).await?;
    let Some(token) = body["access_token"]
        .as_str()
        .filter(|_| status.is_success())
    else {
        let reason = body["error_description"]
            .as_str()
            .unwrap_or("no reason given");
        return Err(upstream(
            NAME,
            format!("could not get an access token ({status}): {reason}"),
        ));
    };

    // Flipkart says how long the token lasts; trust that over any fixed number.
    let lifetime_seconds = body["expires_in"].as_f64().unwrap_or(3600.0);
    sqlx::query(
        "UPDATE flipkart_cred
            SET access_token_enc = $2,
                access_token_expires_at = now() + make_interval(secs => $3)
          WHERE id = $1",
    )
    .bind(&account.id)
    .bind(crypto::encrypt(&state.config.credential_key, token)?)
    .bind(lifetime_seconds)
    .execute(&state.db_pool)
    .await?;

    Ok(token.to_string())
}

/// Turn a failed Flipkart call into our error. If Flipkart rejected the token
/// (401), the stored token is dropped so the next request fetches a new one.
async fn api_error(
    state: &AppState,
    account: &Account,
    status: StatusCode,
    body: &Value,
) -> ApiError {
    if status == StatusCode::UNAUTHORIZED {
        let cleared = sqlx::query(
            "UPDATE flipkart_cred
                SET access_token_enc = NULL, access_token_expires_at = NULL
              WHERE id = $1",
        )
        .bind(&account.id)
        .execute(&state.db_pool)
        .await;
        if let Err(err) = cleared {
            tracing::error!("{NAME}: could not clear the rejected token: {err}");
        }
        return upstream(NAME, "the access token was rejected; try again");
    }

    // Flipkart has no single error format; show whichever field is present.
    let detail = ["message", "error_description", "error", "errorCode"]
        .iter()
        .find_map(|field| body[*field].as_str())
        .or_else(|| body["errors"][0]["message"].as_str())
        .unwrap_or("no message");
    upstream(NAME, format!("{detail} (HTTP {})", status.as_u16()))
}
