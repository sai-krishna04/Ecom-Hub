//! Amazon orders, through the Selling Partner API (SP-API),
//! Orders API v2026-01-01.
//!
//! ```text
//! Access token (valid one hour), from the seller's refresh token:
//!   POST https://api.amazon.com/auth/o2/token
//!        grant_type=refresh_token, refresh_token, client_id, client_secret
//!   sent on every call as the header  x-amz-access-token
//!
//! Host, chosen by amazon_cred.region:
//!   na  https://sellingpartnerapi-na.amazon.com
//!   eu  https://sellingpartnerapi-eu.amazon.com   (includes Amazon India)
//!   fe  https://sellingpartnerapi-fe.amazon.com
//!
//! With AMAZON_SANDBOX=true the hosts are Amazon's sandbox instead (see `sandbox`).
//!
//! By date range:  GET /orders/2026-01-01/orders            (searchOrders)
//!   -> { "orders": [ Order, ... ], "pagination": { "nextToken": "..." } }
//! By order ID:    GET /orders/2026-01-01/orders/{orderId}  (getOrder)
//!   -> { "order": Order }
//! Errors:         { "errors": [ { "code": "...", "message": "..." } ] }
//! ```

pub mod convert;
mod sandbox;

use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

use chrono::{Duration, NaiveDate, Utc};
use reqwest::StatusCode;
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde_json::Value;

use super::{
    OrderList, OrderLookup, Source, Tenant, choose, day_end, day_start, expiry_in, http,
    request_log, send, still_valid,
    stock::{StockAtLocation, StockLevel, StockPage, StockQuery, total},
    token_lock, upstream, utc_text,
};
use crate::{crypto::Aad, entities::amazon_cred, error::ApiError, state::AppState};

const NAME: &str = "amazon";

/// Amazon allows a burst of 20 searchOrders calls, then one every three
/// minutes, so one request never fetches more than 20 pages (2000 orders).
const MAX_PAGES: usize = 20;

/// Extra parts of an order to ask for, most first: every part Amazon offers.
/// BUYER gives the buyer's name and (masked) e-mail, RECIPIENT the delivery
/// address, TAX the buyer's tax registration, PAYMENT payment and financing
/// details; PACKAGES the parcels, PROCEEDS / EXPENSE / PROMOTION the money,
/// CANCELLATION why an order was cancelled.
///
/// Amazon treats buyer, recipient, tax and payment as personal data and may
/// refuse them to an app without the restricted role. Each refusal (400 or
/// 403) moves one step down and asks again; a refusal of the last step is a
/// real error.
const INCLUDED_DATA_STEPS: [&str; 3] = [
    "BUYER,RECIPIENT,TAX,PAYMENT,FULFILLMENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,PACKAGES",
    "RECIPIENT,FULFILLMENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,PACKAGES",
    "FULFILLMENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,PACKAGES",
];

/// The step each account was last answered at, so a refusal is paid for
/// once, not on every request (Amazon's rate limit is tight: a burst of 20,
/// then one call every three minutes). Kept in memory, a few bytes per
/// account; a restart tries the full step again.
static ACCEPTED_STEP: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Default::default);

fn accepted_step(account_id: &str) -> &'static str {
    let steps = ACCEPTED_STEP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    INCLUDED_DATA_STEPS[steps.get(account_id).copied().unwrap_or(0)]
}

fn remember_step(account_id: &str, included_data: &str) {
    if let Some(step) = INCLUDED_DATA_STEPS.iter().position(|s| *s == included_data) {
        ACCEPTED_STEP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(account_id.to_string(), step);
    }
}

/// What to ask for after Amazon answered `status` to a request that asked
/// for `included_data`; `None` if this is not worth another try.
fn after_refusal(status: StatusCode, body: &Value, included_data: &str) -> Option<&'static str> {
    // A 403 is a refused role; a 400 counts only when it is about the data
    // asked for (a bad date or ID is a 400 too, and asking again with less
    // data would only spend Amazon's tight rate limit).
    let about_data = body.to_string().to_lowercase().contains("includeddata");
    let refused =
        status == StatusCode::FORBIDDEN || (status == StatusCode::BAD_REQUEST && about_data);
    if !refused {
        return None;
    }
    let step = INCLUDED_DATA_STEPS
        .iter()
        .position(|step| *step == included_data)?;
    let next = INCLUDED_DATA_STEPS.get(step + 1).copied()?;
    tracing::warn!(
        "{NAME}: {} refused (the app may lack the restricted role); asking for {next}",
        included_data
    );
    Some(next)
}

/// Amazon requires every request to identify the calling application.
const USER_AGENT: &str = "marketplace-middleware/0.1 (Language=Rust)";

// ---------------------------------------------------------------------------
// The two fetches
// ---------------------------------------------------------------------------

pub async fn orders_by_date_range(
    state: &AppState,
    tenant: &Tenant,
    from_date: NaiveDate,
    to_date: NaiveDate,
) -> Result<OrderList, ApiError> {
    let account = load_account(state, tenant).await?;

    let sandbox = state.config.amazon_sandbox;
    let now = Utc::now();
    let mut list = OrderList {
        orders: Vec::new(),
        source: source(state),
        complete: true,
        seller_id: account.seller_id.clone(),
        warnings: Vec::new(),
    };
    // Amazon accepts times only up to two minutes ago, so "now" for a
    // range is three minutes back. A range starting later (in the future,
    // or the first minutes of today) has no orders yet.
    let latest = now - Duration::minutes(3);
    if !sandbox && day_start(from_date) > latest {
        return Ok(list);
    }

    let mut query = vec![
        ("marketplaceIds", account.marketplace_ids.join(",")),
        ("createdAfter", utc_text(day_start(from_date))),
        ("maxResultsPerPage", "100".to_string()),
        ("includedData", accepted_step(&account.id).to_string()),
    ];
    // Always bounded, so orders placed after the range (e.g. just after
    // midnight, when asking for yesterday) never slip in: the range's end,
    // or three minutes ago if that is earlier.
    let end = day_end(to_date).with_timezone(&Utc).min(latest);
    query.push(("createdBefore", utc_text(end.fixed_offset())));
    // The sandbox ignores real dates; it only answers its fixed test request.
    if sandbox {
        query = sandbox::search_query(&account.region);
    }

    let mut account = account;
    let mut token = access_token(state, &account).await?;
    let mut renewed = false;
    let url = format!(
        "{}/orders/2026-01-01/orders",
        api_host(state, &account.region)
    );
    let mut next_token: Option<String> = None;

    for _ in 0..MAX_PAGES {
        // Not enough time left for another page: answer what there is.
        if http::out_of_time() {
            list.complete = false;
            return Ok(list);
        }
        let mut request = state
            .http_client
            .get(&url)
            .header("x-amz-access-token", &token)
            .header("user-agent", USER_AGENT)
            .query(&query);
        if let Some(next) = &next_token {
            request = request.query(&[("paginationToken", next)]);
        }

        let (status, body) = send(NAME, request).await?;
        // A stored token Amazon no longer accepts: get a new one, once,
        // before reading the refusal as anything else.
        if let Some(fresh) = renew_if_refused(state, &mut account, status, &mut renewed).await? {
            token = fresh;
            continue;
        }
        let included = query
            .iter()
            .find(|(name, _)| *name == "includedData")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        // Only the first page can be refused for this; the sandbox is fixed.
        if !sandbox
            && next_token.is_none()
            && let Some(next) = after_refusal(status, &body, &included)
        {
            for (name, value) in query.iter_mut() {
                if *name == "includedData" {
                    *value = next.to_string();
                }
            }
            continue;
        }
        if status != StatusCode::OK {
            return Err(api_error(status, &body));
        }
        if next_token.is_none() && !sandbox {
            remember_step(&account.id, &included);
        }
        if let Some(orders) = body["orders"].as_array() {
            list.orders.extend(orders.iter().cloned());
        }

        // `pagination` is absent on the last page. The sandbox's mock order
        // comes with a next-page token that leads nowhere, so stop after one.
        next_token = body["pagination"]["nextToken"].as_str().map(str::to_string);
        if next_token.is_none() || sandbox {
            return Ok(list);
        }
    }

    list.complete = false;
    Ok(list)
}

pub async fn order_by_id(
    state: &AppState,
    tenant: &Tenant,
    order_id: &str,
) -> Result<OrderLookup, ApiError> {
    let account = load_account(state, tenant).await?;

    // The sandbox only answers when asked for exactly the parts it expects.
    let included_data = if state.config.amazon_sandbox {
        sandbox::included_data_for(order_id)
    } else {
        accepted_step(&account.id)
    };

    let mut account = account;
    let mut token = access_token(state, &account).await?;
    let mut url = reqwest::Url::parse(&api_host(state, &account.region))
        .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?;
    // `push` escapes the order ID, so it cannot change the path.
    url.path_segments_mut()
        .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?
        .extend(["orders", "2026-01-01", "orders", order_id]);

    let get = |included_data: &str, token: &str| {
        state
            .http_client
            .get(url.clone())
            .header("x-amz-access-token", token)
            .header("user-agent", USER_AGENT)
            .query(&[("includedData", included_data)])
    };

    let mut asked = included_data;
    let (mut status, mut body) = send(NAME, get(asked, &token)).await?;
    let mut renewed = false;
    if let Some(fresh) = renew_if_refused(state, &mut account, status, &mut renewed).await? {
        token = fresh;
        (status, body) = send(NAME, get(asked, &token)).await?;
    }
    while !state.config.amazon_sandbox
        && let Some(next) = after_refusal(status, &body, asked)
    {
        asked = next;
        (status, body) = send(NAME, get(asked, &token)).await?;
    }
    if status == StatusCode::OK && !state.config.amazon_sandbox {
        remember_step(&account.id, asked);
    }
    match status {
        StatusCode::OK => Ok(OrderLookup {
            order: body.get("order").filter(|order| !order.is_null()).cloned(),
            source: source(state),
            seller_id: account.seller_id,
        }),
        StatusCode::NOT_FOUND => Ok(OrderLookup {
            order: None,
            source: source(state),
            seller_id: account.seller_id,
        }),
        // The sandbox answers an order ID it does not know with a 400.
        StatusCode::BAD_REQUEST if state.config.amazon_sandbox => {
            Err(ApiError::BadRequest(format!(
                "The Amazon sandbox only knows these order IDs: {}",
                sandbox::known_order_ids().join(", ")
            )))
        }
        _ => Err(api_error(status, &body)),
    }
}

// ---------------------------------------------------------------------------
// Stock
// ---------------------------------------------------------------------------

/// Listings per page of searchListingsItems (Amazon's most).
const STOCK_PAGE_SIZE: usize = 20;

/// Pages read in one request at most (1200 listings); the answer then says
/// where to go on. Amazon allows about five calls a second.
const STOCK_PAGES: usize = 60;

/// The seller's listings and their stock (Listings Items API,
/// searchListingsItems): every listing page by page, or only the SKUs asked
/// for (20 a call).
///
/// ```text
/// GET /listings/2021-08-01/items/{sellerId}
///     ?marketplaceIds=..&includedData=summaries,attributes,fulfillmentAvailability
///     &pageSize=20[&pageToken=..]  or  [&identifiers=SKU,SKU&identifiersType=SKU]
/// -> { numberOfResults, pagination: { nextToken }, items: [ { sku, summaries:
///      [ { asin, itemName, status: [..] } ], fulfillmentAvailability:
///      [ { fulfillmentChannelCode, quantity } ], attributes: { color:
///      [ { value } ], .. } } ] }
/// ```
pub async fn stock(
    state: &AppState,
    tenant: &Tenant,
    query: &StockQuery,
) -> Result<StockPage, ApiError> {
    if state.config.amazon_sandbox {
        return Err(ApiError::BadRequest(
            "stock cannot be read from the Amazon sandbox".to_string(),
        ));
    }
    let mut account = load_account(state, tenant).await?;
    let mut token = access_token(state, &account).await?;
    let mut renewed = false;
    let mut url = reqwest::Url::parse(&api_host(state, &account.region))
        .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?;
    url.path_segments_mut()
        .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?
        .extend([
            "listings",
            "2021-08-01",
            "items",
            account.seller_id.as_str(),
        ]);

    let mut page = StockPage {
        seller_id: account.seller_id.clone(),
        complete: true,
        ..StockPage::default()
    };
    // The SKUs asked for, 20 a call; or every listing, page after page.
    let batches: Vec<Option<&[String]>> = if query.skus.is_empty() {
        vec![None]
    } else {
        query.skus.chunks(STOCK_PAGE_SIZE).map(Some).collect()
    };
    let mut next = query.page.clone();
    let mut calls = 0;
    for batch in batches {
        loop {
            if calls == STOCK_PAGES || http::out_of_time() {
                page.complete = false;
                page.next_page = next;
                if batch.is_some() {
                    page.warnings
                        .push("stopped early to answer in time; ask for fewer SKUs".to_string());
                }
                return Ok(page);
            }
            calls += 1;
            let mut params = vec![
                ("marketplaceIds", account.marketplace_ids.join(",")),
                (
                    "includedData",
                    "summaries,attributes,fulfillmentAvailability".to_string(),
                ),
                ("pageSize", STOCK_PAGE_SIZE.to_string()),
            ];
            match batch {
                Some(skus) => {
                    params.push(("identifiers", skus.join(",")));
                    params.push(("identifiersType", "SKU".to_string()));
                }
                None => {
                    if let Some(token) = &next {
                        params.push(("pageToken", token.clone()));
                    }
                }
            }
            let request = state
                .http_client
                .get(url.clone())
                .header("x-amz-access-token", &token)
                .header("user-agent", USER_AGENT)
                .query(&params);
            let (status, body) = send(NAME, request).await?;
            if let Some(fresh) = renew_if_refused(state, &mut account, status, &mut renewed).await?
            {
                token = fresh;
                calls -= 1;
                continue;
            }
            if status != StatusCode::OK {
                return Err(api_error(status, &body));
            }
            let found: Vec<StockLevel> = body["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(stock_level)
                .collect();
            if let Some(skus) = batch {
                page.not_found.extend(
                    skus.iter()
                        .filter(|sku| !found.iter().any(|item| &item.sku == *sku))
                        .cloned(),
                );
            }
            page.items.extend(found);
            next = body["pagination"]["nextToken"].as_str().map(str::to_string);
            if batch.is_some() || next.is_none() {
                break;
            }
        }
    }
    Ok(page)
}

/// One listing of searchListingsItems in the common stock shape. The
/// quantity is the seller's own ("DEFAULT" channel), not stock held by
/// Amazon (FBA).
fn stock_level(item: &Value) -> StockLevel {
    let summary = &item["summaries"][0];
    let text = |value: &Value| value.as_str().map(str::to_string);
    let channels: Vec<StockAtLocation> = item["fulfillmentAvailability"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|channel| StockAtLocation {
            location_id: text(&channel["fulfillmentChannelCode"]),
            available: channel["quantity"].as_i64(),
            ..StockAtLocation::default()
        })
        .collect();
    let statuses: Vec<&str> = summary["status"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    StockLevel {
        sku: text(&item["sku"]).unwrap_or_default(),
        title: text(&summary["itemName"]),
        quantity: total(
            channels
                .iter()
                .filter(|c| c.location_id.as_deref() == Some("DEFAULT"))
                .map(|c| c.available),
        ),
        status: (!statuses.is_empty()).then(|| statuses.join(",")),
        product_id: text(&summary["asin"]),
        colour: text(&item["attributes"]["color"][0]["value"]),
        image: text(&summary["mainImage"]["link"]),
        locations: channels,
        ..StockLevel::default()
    }
}

// ---------------------------------------------------------------------------
// Credentials and access token
// ---------------------------------------------------------------------------

/// One row of `amazon_cred`, with the secrets decrypted.
struct Account {
    id: String,
    org_id: String,
    seller_id: String,
    region: String,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    marketplace_ids: Vec<String>,
    /// The stored access token, if it is still valid for a while.
    access_token: Option<String>,
}

const TABLE: &str = "amazon_cred";

/// The organization's Amazon seller account this request is about.
async fn load_account(state: &AppState, tenant: &Tenant) -> Result<Account, ApiError> {
    let rows = amazon_cred::Entity::find()
        .filter(amazon_cred::Column::OrgId.eq(&tenant.org_id))
        .filter(amazon_cred::Column::IsActive.eq(true))
        .all(&state.db)
        .await?;
    let row = choose(
        NAME,
        rows,
        |row| row.seller_id.clone(),
        tenant.seller.as_deref(),
    )?;
    request_log::set_seller(&row.seller_id);

    let keys = &state.config.keyring;
    let aad = |column| Aad::new(&row.org_id, TABLE, &row.id, column);
    let access_token = match &row.access_token_enc {
        Some(sealed) if still_valid(row.access_token_expires_at) => {
            Some(keys.open(sealed, aad("access_token_enc"))?)
        }
        _ => None,
    };
    Ok(Account {
        client_secret: keys.open(&row.client_secret_enc, aad("client_secret_enc"))?,
        refresh_token: keys.open(&row.refresh_token_enc, aad("refresh_token_enc"))?,
        access_token,
        id: row.id,
        org_id: row.org_id,
        seller_id: row.seller_id,
        region: row.region,
        client_id: row.client_id,
        marketplace_ids: row.amazon_marketplace_ids,
    })
}

/// The stored access token if it is still valid; otherwise a new one from
/// Amazon, which is then stored (sealed) for the next requests. One request
/// per account fetches it; the others wait and use the one it stored.
async fn access_token(state: &AppState, account: &Account) -> Result<String, ApiError> {
    if let Some(token) = &account.access_token {
        return Ok(token.clone());
    }
    let lock = token_lock(&format!("{TABLE}:{}", account.id));
    let _guard = lock.lock().await;

    // Another request may have stored one while this one waited.
    let row = amazon_cred::Entity::find_by_id(account.id.clone())
        .filter(amazon_cred::Column::OrgId.eq(&account.org_id))
        .one(&state.db)
        .await?;
    if let Some(row) = row
        && let Some(sealed) = &row.access_token_enc
        && still_valid(row.access_token_expires_at)
    {
        let aad = Aad::new(&account.org_id, TABLE, &account.id, "access_token_enc");
        return state.config.keyring.open(sealed, aad);
    }

    let request = state
        .http_client
        .post(&state.config.amazon_token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", account.refresh_token.as_str()),
            ("client_id", account.client_id.as_str()),
            ("client_secret", account.client_secret.as_str()),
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

    let lifetime_seconds = body["expires_in"].as_f64().unwrap_or(3600.0);
    let aad = Aad::new(&account.org_id, TABLE, &account.id, "access_token_enc");
    amazon_cred::Entity::update_many()
        .set(amazon_cred::ActiveModel {
            access_token_enc: Set(Some(state.config.keyring.seal(token, aad)?)),
            access_token_expires_at: Set(Some(expiry_in(lifetime_seconds))),
            ..Default::default()
        })
        .filter(amazon_cred::Column::Id.eq(&account.id))
        .filter(amazon_cred::Column::OrgId.eq(&account.org_id))
        .exec(&state.db)
        .await?;

    Ok(token.to_string())
}

/// After a 401 or 403 on a stored (cached) token: forget that token and get
/// a new one, once per fetch. Amazon can revoke a token before its expiry;
/// without this every request would fail until the cached one ran out.
/// Returns the new token, or None if there is nothing to renew.
async fn renew_if_refused(
    state: &AppState,
    account: &mut Account,
    status: StatusCode,
    renewed: &mut bool,
) -> Result<Option<String>, ApiError> {
    let refused = matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
    if !refused || *renewed || account.access_token.is_none() || state.config.amazon_sandbox {
        return Ok(None);
    }
    *renewed = true;
    tracing::warn!("{NAME}: the stored access token was refused; getting a new one");
    amazon_cred::Entity::update_many()
        .col_expr(
            amazon_cred::Column::AccessTokenEnc,
            Expr::value(Option::<Vec<u8>>::None),
        )
        .col_expr(
            amazon_cred::Column::AccessTokenExpiresAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(amazon_cred::Column::Id.eq(&account.id))
        .filter(amazon_cred::Column::OrgId.eq(&account.org_id))
        .exec(&state.db)
        .await?;
    account.access_token = None;
    access_token(state, account).await.map(Some)
}

/// Real API or Amazon's sandbox, as chosen by `AMAZON_SANDBOX`.
fn source(state: &AppState) -> Source {
    if state.config.amazon_sandbox {
        Source::Sandbox
    } else {
        Source::Live
    }
}

fn api_host(state: &AppState, region: &str) -> String {
    if let Some(test_url) = &state.config.amazon_api_url {
        return test_url.clone();
    }
    if state.config.amazon_sandbox {
        return sandbox::host(region).to_string();
    }
    match region {
        "na" => "https://sellingpartnerapi-na.amazon.com",
        "fe" => "https://sellingpartnerapi-fe.amazon.com",
        _ => "https://sellingpartnerapi-eu.amazon.com",
    }
    .to_string()
}

/// Turn Amazon's `{"errors":[{"code","message"}]}` into our error.
fn api_error(status: StatusCode, body: &Value) -> ApiError {
    let error = &body["errors"][0];
    let code = error["code"].as_str().unwrap_or("error");
    let message = error["message"].as_str().unwrap_or("no message");
    // `details` is optional and often holds the actual reason.
    let details = error["details"]
        .as_str()
        .filter(|details| !details.is_empty() && *details != message);
    let reason = match details {
        Some(details) => format!("{message} {details}"),
        None => message.to_string(),
    };
    upstream(NAME, format!("{code}: {reason} (HTTP {})", status.as_u16()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_asks_for_less_step_by_step() {
        let [all, recipient, none] = INCLUDED_DATA_STEPS;
        let about_data = serde_json::json!({"errors": [{"message": "Invalid includedData value"}]});
        let other = serde_json::json!({"errors": [{"message": "createdAfter is invalid"}]});
        assert_eq!(
            after_refusal(StatusCode::FORBIDDEN, &other, all),
            Some(recipient)
        );
        assert_eq!(
            after_refusal(StatusCode::BAD_REQUEST, &about_data, recipient),
            Some(none)
        );
        // A 400 about something else (a date, an ID) is reported, not retried.
        assert_eq!(after_refusal(StatusCode::BAD_REQUEST, &other, all), None);
        // Nothing personal left to give up: the error is reported.
        assert_eq!(after_refusal(StatusCode::FORBIDDEN, &other, none), None);
        // Other failures are not about personal data.
        assert_eq!(after_refusal(StatusCode::UNAUTHORIZED, &other, all), None);
        assert_eq!(
            after_refusal(StatusCode::TOO_MANY_REQUESTS, &other, all),
            None
        );
        // A sandbox value (not one of the steps) is never changed.
        assert_eq!(
            after_refusal(
                StatusCode::BAD_REQUEST,
                &about_data,
                "RECIPIENT,PROCEEDS,FULFILLMENT"
            ),
            None
        );
    }

    #[test]
    fn a_listing_shows_the_sellers_own_stock() {
        let item = serde_json::json!({
            "sku": "NMTS-1-M",
            "summaries": [{ "asin": "B0X", "itemName": "Tee", "status": ["BUYABLE", "DISCOVERABLE"] }],
            "fulfillmentAvailability": [
                { "fulfillmentChannelCode": "DEFAULT", "quantity": 29 },
                { "fulfillmentChannelCode": "AMAZON_IN", "quantity": 5 }
            ]
        });
        let level = stock_level(&item);
        assert_eq!(level.sku, "NMTS-1-M");
        assert_eq!(level.product_id.as_deref(), Some("B0X"));
        assert_eq!(level.status.as_deref(), Some("BUYABLE,DISCOVERABLE"));
        // FBA stock (AMAZON_IN) is Amazon's, not counted.
        assert_eq!(level.quantity, Some(29));
        assert_eq!(level.locations.len(), 2);
        // No seller-fulfilled channel: no quantity, not zero.
        assert_eq!(
            stock_level(&serde_json::json!({ "sku": "X" })).quantity,
            None
        );
    }
}
