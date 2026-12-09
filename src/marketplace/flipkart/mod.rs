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
//!
//! Then, for addresses: GET /sellers/v3/shipments/{id},{id},...  (25 at a time)
//!   -> per shipment: deliveryAddress, sellerAddress, buyerDetails,
//!      subShipments (courier and tracking), ...
//!   Each entry is attached to its shipment as `details`.
//! And invoices:   GET /sellers/v3/shipments/{id},{id},.../invoices  (JSON)
//!   -> invoice number and date, per-item invoice amount and GST rates;
//!   attached to each shipment as `invoice`.
//!   If either call fails, the orders are still answered without that part.
//! ```

pub mod convert;

use chrono::{NaiveDate, Utc};
use futures_util::{StreamExt, stream};
use reqwest::{RequestBuilder, StatusCode, Url};
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
use serde_json::{Value, json};

use super::{
    OrderList, OrderLookup, Source, Tenant, choose, day_end, day_start, expiry_in, http, ist,
    request_log, send, still_valid,
    stock::{StockAtLocation, StockLevel, StockPage, StockQuery, total},
    token_lock, upstream,
};
use crate::{crypto::Aad, entities::flipkart_cred, error::ApiError, state::AppState};

const NAME: &str = "flipkart";

/// Flipkart returns at most 20 shipments per page.
const PAGE_SIZE: u32 = 20;

/// Upper limit of pages for each search (1000 shipments). Each search has
/// its own allowance, so a busy state never starves the others; the answer
/// says `complete: false` if any search was cut short.
const MAX_PAGES: usize = 50;

/// Shipments per details call: Flipkart recommends at most 25.
const DETAILS_BATCH: usize = 25;

/// Details calls in flight at once, instead of one after another.
const DETAILS_AT_ONCE: usize = 4;

/// Most calls to the returns API in one request (see `fetch_returns`).
const RETURN_CALLS: usize = 40;

// ---------------------------------------------------------------------------
// The two fetches
// ---------------------------------------------------------------------------

pub async fn orders_by_date_range(
    state: &AppState,
    tenant: &Tenant,
    from_date: NaiveDate,
    to_date: NaiveDate,
) -> Result<OrderList, ApiError> {
    let mut account = load_account(state, tenant).await?;
    let mut token = access_token(state, &account).await?;
    // The Flipkart API address, https://api.flipkart.net (see `config`),
    // without a trailing slash.
    let base = state
        .config
        .flipkart_api_url
        .trim_end_matches('/')
        .to_string();
    let mut list = OrderList {
        orders: Vec::new(),
        source: Source::Live,
        complete: true,
        seller_id: account.seller_id.clone(),
        warnings: Vec::new(),
    };
    'searches: for filter in searches(from_date, to_date) {
        let mut pages_left = MAX_PAGES;
        // Page addresses already fetched: one seen again ends this search
        // (Flipkart handing back the same page would repeat its shipments).
        let mut seen_pages: Vec<String> = Vec::new();
        // The first page is a POST of the filter; the next ones GET the
        // address Flipkart hands back.
        let body = json!({ "filter": filter, "pagination": { "pageSize": PAGE_SIZE } });
        let mut next: Option<String> = None;

        loop {
            if pages_left == 0 {
                list.complete = false;
                break;
            }
            if http::out_of_time() {
                list.complete = false;
                list.warnings
                    .push("stopped early to answer in time".to_string());
                break 'searches;
            }
            pages_left -= 1;

            let build = |token: &str| match &next {
                None => state
                    .http_client
                    .post(format!("{base}/sellers/v3/shipments/filter/"))
                    .bearer_auth(token)
                    .json(&body),
                Some(url) => state.http_client.get(url).bearer_auth(token),
            };
            let (status, page) = call(state, &mut account, &mut token, build).await?;
            if status != StatusCode::OK {
                return Err(api_error(status, &page));
            }
            if let Some(shipments) = page["shipments"].as_array() {
                list.orders.extend(shipments.iter().cloned());
            }

            let next_page = page["nextPageUrl"].as_str().filter(|url| !url.is_empty());
            match next_page {
                Some(next_page) if page["hasMore"].as_bool() == Some(true) => {
                    let url = next_page_url(&base, next_page)?;
                    if seen_pages.contains(&url) {
                        tracing::warn!("{NAME}: the same page came back twice; search ended");
                        list.complete = false;
                        break;
                    }
                    seen_pages.push(url.clone());
                    next = Some(url);
                }
                _ => break,
            }
        }
    }

    // A shipment that changed state during the searches (e.g. packed, then
    // cancelled) is in two of them: keep it once, as the later search saw it.
    list.orders = latest_per_shipment(std::mem::take(&mut list.orders));
    if !list.orders.is_empty() {
        // Details and returns are independent: fetched side by side.
        let (warnings, (returns, failure)) = tokio::join!(
            add_details(state, &token, &mut list.orders),
            fetch_returns(state, &token, from_date),
        );
        list.warnings.extend(warnings);
        attach_returns(&mut list.orders, returns);
        if let Some(err) = failure {
            tracing::warn!("{NAME}: returns not all read: {err}");
            list.warnings.push(format!(
                "returns could not all be read ({err}); some returned items may show as delivered"
            ));
        }
    }
    Ok(list)
}

/// Send a request with the current token; if Flipkart refuses the token
/// (401), drop it, get a new one and send once more.
async fn call(
    state: &AppState,
    account: &mut Account,
    token: &mut String,
    build: impl Fn(&str) -> RequestBuilder,
) -> Result<(StatusCode, Value), ApiError> {
    let (status, body) = send(NAME, build(token)).await?;
    if status != StatusCode::UNAUTHORIZED || account.renewed {
        return Ok((status, body));
    }
    tracing::warn!("{NAME}: the stored access token was refused; getting a new one");
    account.renewed = true;
    clear_token(state, account).await;
    account.access_token = None;
    *token = access_token(state, account).await?;
    send(NAME, build(token)).await
}

/// Every return (by buyers and by couriers) raised since the range began:
/// returns come after the order, so they are looked for up to now.
///
/// Flipkart's own next-page address for returns fails (HTTP 500,
/// DEPENDENT_SYSTEM_CALL_FAILED, seen 2026-12-09), so it is not followed: a
/// window whose answer says `hasMore` is split in half and each half asked
/// for, until every window fits in one page. If a window still fails, what
/// was read is kept and the error comes back as the second value.
async fn fetch_returns(
    state: &AppState,
    token: &str,
    from_date: NaiveDate,
) -> (Vec<Value>, Option<String>) {
    let end = Utc::now() - chrono::Duration::minutes(1);
    let start = day_start(from_date).with_timezone(&Utc);
    let mut returns: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut calls = 0;
    for source in ["customer_return", "courier_return"] {
        let mut windows = vec![(start, end)];
        while let Some((after, before)) = windows.pop() {
            if http::out_of_time() {
                return (returns, Some("no time left".to_string()));
            }
            if calls == RETURN_CALLS {
                return (
                    returns,
                    Some(format!("more than {RETURN_CALLS} calls needed")),
                );
            }
            calls += 1;
            let page = match returns_page(state, token, source, after, before).await {
                Ok(page) => page,
                Err(err) => return (returns, Some(err)),
            };
            let more = page["hasMore"].as_bool() == Some(true);
            let span = before - after;
            if more && span > chrono::Duration::minutes(10) {
                // Too many for one page: ask for each half instead.
                let middle = after + span / 2;
                windows.push((middle, before));
                windows.push((after, middle));
                continue;
            }
            for item in page["returnItems"].as_array().into_iter().flatten() {
                let key = item["returnId"]
                    .as_str()
                    .map(|id| format!("{id}/{}", item["orderItemId"]))
                    .unwrap_or_else(|| item.to_string());
                if seen.insert(key) {
                    returns.push(item.clone());
                }
            }
            if more {
                return (
                    returns,
                    Some("too many returns in ten minutes to read them all".to_string()),
                );
            }
        }
    }
    (returns, None)
}

/// One page of returns of one kind created in [after, before).
async fn returns_page(
    state: &AppState,
    token: &str,
    source: &str,
    after: chrono::DateTime<Utc>,
    before: chrono::DateTime<Utc>,
) -> Result<Value, String> {
    let base = state.config.flipkart_api_url.trim_end_matches('/');
    let time = |at: chrono::DateTime<Utc>| {
        at.with_timezone(&ist())
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
    };
    let request = state
        .http_client
        .get(format!("{base}/sellers/v2/returns"))
        .bearer_auth(token)
        .query(&[
            ("source", source),
            ("createdAfter", time(after).as_str()),
            ("createdBefore", time(before).as_str()),
        ]);
    let (status, body) = send(NAME, request).await.map_err(|err| err.parts().1)?;
    if status != StatusCode::OK {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    Ok(body)
}

/// Put each return on the shipment holding its order item, under `returns`.
fn attach_returns(shipments: &mut [Value], returns: Vec<Value>) {
    for ret in returns {
        let Some(item_id) = ret["orderItemId"].as_str().map(str::to_string) else {
            continue;
        };
        let holder = shipments.iter_mut().find(|shipment| {
            shipment["orderItems"].as_array().is_some_and(|lines| {
                lines
                    .iter()
                    .any(|l| l["orderItemId"].as_str() == Some(&item_id))
            })
        });
        if let Some(object) = holder.and_then(Value::as_object_mut) {
            match object.get_mut("returns") {
                Some(Value::Array(list)) => list.push(ret),
                _ => {
                    object.insert("returns".to_string(), json!([ret]));
                }
            }
        }
    }
}

/// One entry per shipment ID, the last one seen, in first-seen order.
/// Shipments without an ID are kept as they are.
fn latest_per_shipment(shipments: Vec<Value>) -> Vec<Value> {
    let mut kept: Vec<Value> = Vec::with_capacity(shipments.len());
    let mut at: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for shipment in shipments {
        match shipment["shipmentId"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => match at.get(id) {
                Some(&index) => kept[index] = shipment,
                None => {
                    at.insert(id.to_string(), kept.len());
                    kept.push(shipment);
                }
            },
            None => kept.push(shipment),
        }
    }
    kept
}

pub async fn order_by_id(
    state: &AppState,
    tenant: &Tenant,
    order_id: &str,
) -> Result<OrderLookup, ApiError> {
    let mut account = load_account(state, tenant).await?;
    let mut token = access_token(state, &account).await?;
    let base = state
        .config
        .flipkart_api_url
        .trim_end_matches('/')
        .to_string();
    let build = |token: &str| {
        state
            .http_client
            .get(format!("{base}/sellers/v3/shipments"))
            .bearer_auth(token)
            .query(&[("orderIds", order_id)])
    };

    let (status, body) = call(state, &mut account, &mut token, build).await?;
    match status {
        StatusCode::OK => {
            let mut shipments = body["shipments"].as_array().cloned().unwrap_or_default();
            add_details(state, &token, &mut shipments).await;
            Ok(OrderLookup {
                order: as_order(order_id, shipments),
                source: Source::Live,
                seller_id: account.seller_id,
            })
        }
        StatusCode::NOT_FOUND => Ok(OrderLookup {
            order: None,
            source: Source::Live,
            seller_id: account.seller_id,
        }),
        _ => Err(api_error(status, &body)),
    }
}

/// Attach to each shipment Flipkart's details for it (addresses, courier) as
/// `details`, and its invoice as `invoice`. A failure here is logged, not
/// returned: the orders are still worth answering without them. Each batch is
/// tried on its own, so one failed batch (e.g. invoices of shipments not yet
/// invoiced) does not leave the other batches without theirs.
///
/// Returns a warning for each part that could not be had, for the answer.
/// Invoices are asked for only for shipments that can have one (dispatched
/// or later): a shipment not yet invoiced has none, and asking is no failure.
async fn add_details(state: &AppState, token: &str, shipments: &mut [Value]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut invoiced: Vec<String> = Vec::new();
    for shipment in shipments.iter() {
        if let Some(id) = shipment["shipmentId"].as_str().filter(|id| !id.is_empty())
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_string());
            if may_have_invoice(shipment) {
                invoiced.push(id.to_string());
            }
        }
    }
    let jobs: Vec<DetailsJob> = ids
        .chunks(DETAILS_BATCH)
        .map(|batch| DetailsJob {
            ids: batch.to_vec(),
            part: None,
            key: "details",
        })
        .chain(invoiced.chunks(DETAILS_BATCH).map(|batch| DetailsJob {
            ids: batch.to_vec(),
            part: Some("invoices"),
            key: "invoice",
        }))
        .collect();
    let results: Vec<DetailsResult> = stream::iter(jobs)
        .map(|job| run_details_job(state, token, job))
        .buffer_unordered(DETAILS_AT_ONCE)
        .collect()
        .await;

    let mut warnings = Vec::new();
    for (count, key, result) in results {
        match result {
            Ok(entries) => attach(shipments, entries, key),
            Err(err) => {
                let what = if key == "details" {
                    "details (addresses, courier)"
                } else {
                    "invoices"
                };
                tracing::warn!("{NAME}: {what} of {count} shipment(s) unavailable: {err}");
                warnings.push(format!(
                    "{what} of {count} shipment(s) could not be read ({err})"
                ));
            }
        }
    }
    warnings
}

/// One details call: these shipments, this part (None: the details).
struct DetailsJob {
    ids: Vec<String>,
    part: Option<&'static str>,
    key: &'static str,
}

/// Shipments asked about, which part, and what came back.
type DetailsResult = (usize, &'static str, Result<Vec<Value>, String>);

async fn run_details_job(state: &AppState, token: &str, job: DetailsJob) -> DetailsResult {
    if http::out_of_time() {
        return (job.ids.len(), job.key, Err("no time left".to_string()));
    }
    let result = fetch_details(state, token, &job.ids, job.part).await;
    (job.ids.len(), job.key, result)
}

/// Whether a shipment has reached the point where Flipkart invoices it.
fn may_have_invoice(shipment: &Value) -> bool {
    shipment["orderItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| line["status"].as_str())
        .any(|status| {
            matches!(
                status,
                "READY_TO_DISPATCH"
                    | "PICKUP_COMPLETE"
                    | "SHIPPED"
                    | "DELIVERED"
                    | "RETURN_REQUESTED"
                    | "RETURNED"
            )
        })
}

/// The details (`part` None) or another part, e.g. "invoices", of shipments.
async fn fetch_details(
    state: &AppState,
    token: &str,
    ids: &[String],
    part: Option<&str>,
) -> Result<Vec<Value>, String> {
    let mut url = details_url(&state.config.flipkart_api_url, ids)?;
    if let Some(part) = part {
        url.path_segments_mut()
            .map_err(|()| "the Flipkart API address cannot take a path".to_string())?
            .push(part);
    }
    // The invoice call answers with a PDF unless JSON is asked for.
    let request = state
        .http_client
        .get(url)
        .bearer_auth(token)
        .header("accept", "application/json");
    let (status, body) = send(NAME, request)
        .await
        .map_err(|err| format!("{err:?}"))?;
    if status != StatusCode::OK {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    // Documented as a list under "shipments" (details) or "invoices"
    // (sometimes a single object); accept a bare list as well.
    let entries = ["shipments", "invoices", "invoice"]
        .iter()
        .find_map(|key| match &body[*key] {
            Value::Array(list) => Some(list.clone()),
            Value::Object(_) => Some(vec![body[*key].clone()]),
            _ => None,
        })
        .or_else(|| body.as_array().cloned())
        .unwrap_or_default();
    Ok(entries)
}

/// `{base}/sellers/v3/shipments/{id},{id},...`. The IDs go in as one path
/// segment, so they are escaped, not pasted.
fn details_url(base: &str, ids: &[String]) -> Result<Url, String> {
    let mut url = Url::parse(base).map_err(|err| err.to_string())?;
    url.path_segments_mut()
        .map_err(|()| "the Flipkart API address cannot take a path".to_string())?
        .pop_if_empty()
        .extend(["sellers", "v3", "shipments", &ids.join(",")]);
    Ok(url)
}

/// Put each entry on the shipment with its `shipmentId`, under `key`.
fn attach(shipments: &mut [Value], entries: Vec<Value>, key: &str) {
    for entry in entries {
        let Some(id) = entry["shipmentId"].as_str().map(str::to_string) else {
            continue;
        };
        for shipment in shipments.iter_mut() {
            if shipment["shipmentId"].as_str() == Some(&id)
                && let Some(object) = shipment.as_object_mut()
            {
                object.insert(key.to_string(), entry.clone());
            }
        }
    }
}

/// An order is the list of its shipments; no shipments means no such order.
fn as_order(order_id: &str, shipments: Vec<Value>) -> Option<Value> {
    (!shipments.is_empty()).then(|| json!({ "orderId": order_id, "shipments": shipments }))
}

/// The filters that together cover every shipment ordered in the date range.
/// Flipkart requires a `type` on each search and, for some types, a further
/// split, so one date range needs eight searches.
fn searches(from_date: NaiveDate, to_date: NaiveDate) -> Vec<Value> {
    // Flipkart reads these as ISO date-times; the +05:30 offset is explicit.
    let order_date = json!({
        "from": day_start(from_date).to_rfc3339_opts(chrono::SecondsFormat::Millis, false),
        "to": day_end(to_date).to_rfc3339_opts(chrono::SecondsFormat::Millis, false),
    });

    let mut filters = vec![json!({
        "type": "preDispatch",
        "states": ["APPROVED", "PACKING_IN_PROGRESS", "PACKED", "FORM_FAILED", "READY_TO_DISPATCH"],
        "orderDate": order_date,
    })];
    // Dispatched shipments must be asked for separately per shipment type.
    // PICKUP_COMPLETE gets its own search: listed together with SHIPPED and
    // DELIVERED, Flipkart answers with no shipments at all (seen 2026-12-08).
    for shipment_type in ["NORMAL", "SELF"] {
        for states in [&["SHIPPED", "DELIVERED"][..], &["PICKUP_COMPLETE"]] {
            filters.push(json!({
                "type": "postDispatch",
                "states": states,
                "shipmentTypes": [shipment_type],
                "orderDate": order_date,
            }));
        }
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

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn pickup_complete_is_never_mixed_with_other_states() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let filters = searches(day, day);
        assert_eq!(filters.len(), 8);
        for filter in filters.iter().filter(|f| f["type"] == "postDispatch") {
            let states = filter["states"].as_array().unwrap();
            let pickup = states.iter().any(|s| s == "PICKUP_COMPLETE");
            assert!(!pickup || states.len() == 1, "{filter}");
        }
    }
}

/// The full address of the next page. Flipkart may send a path or a full URL;
/// either way the request only ever goes to the Flipkart API host, because it
/// carries the access token.
fn next_page_url(base: &str, next_page: &str) -> Result<String, ApiError> {
    let base = base.trim_end_matches('/');
    if next_page.starts_with("http") {
        // Same scheme, host and port as the API address, compared parsed
        // (a plain prefix check would accept https://api.flipkart.net.evil).
        let same_origin = match (url::Url::parse(next_page), url::Url::parse(base)) {
            (Ok(next), Ok(api)) => next.origin() == api.origin(),
            _ => false,
        };
        return if same_origin {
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
// Stock
// ---------------------------------------------------------------------------

/// SKUs per listings call.
const STOCK_BATCH: usize = 10;

/// The listings of the SKUs asked for and their stock (Listings API v3).
/// Flipkart cannot list every listing, so SKUs are required.
///
/// ```text
/// GET /sellers/listings/v3/{sku},{sku},...
/// -> { "available": { "<sku>": { product_id (FSN), listing_id, product_title,
///        listing_status, locations: [ { id, status, inventory } ], ... } },
///      "invalid" | "unavailable": [ ... ]   (SKUs Flipkart does not have) }
/// ```
pub async fn stock(
    state: &AppState,
    tenant: &Tenant,
    query: &StockQuery,
) -> Result<StockPage, ApiError> {
    if query.skus.is_empty() {
        return Err(ApiError::BadRequest(
            "Flipkart stock can only be read by SKU: give skus (at most 100)".to_string(),
        ));
    }
    if let Some(sku) = query.skus.iter().find(|sku| sku.contains(',')) {
        return Err(ApiError::BadRequest(format!("{sku:?} is not a SKU")));
    }
    let mut account = load_account(state, tenant).await?;
    let mut token = access_token(state, &account).await?;
    let base = state
        .config
        .flipkart_api_url
        .trim_end_matches('/')
        .to_string();
    let mut page = StockPage {
        seller_id: account.seller_id.clone(),
        complete: true,
        ..StockPage::default()
    };
    for batch in query.skus.chunks(STOCK_BATCH) {
        if http::out_of_time() {
            page.complete = false;
            page.warnings
                .push("stopped early to answer in time; ask for fewer SKUs".to_string());
            break;
        }
        let mut url =
            Url::parse(&base).map_err(|_| upstream(NAME, "the API address is not a valid URL"))?;
        // One path segment: escaped (a SKU cannot change the path), commas kept.
        url.path_segments_mut()
            .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?
            .pop_if_empty()
            .extend(["sellers", "listings", "v3", batch.join(",").as_str()]);
        let build = |token: &str| state.http_client.get(url.clone()).bearer_auth(token);
        let (status, body) = call(state, &mut account, &mut token, build).await?;
        if status != StatusCode::OK {
            return Err(api_error(status, &body));
        }
        let available = body["available"].as_object();
        for sku in batch {
            match available.and_then(|listings| listings.get(sku)) {
                Some(listing) => page.items.push(stock_level(sku, listing)),
                None => page.not_found.push(sku.clone()),
            }
        }
    }
    Ok(page)
}

/// One Flipkart listing in the common stock shape: the quantity is the
/// inventory of its enabled locations.
fn stock_level(sku: &str, listing: &Value) -> StockLevel {
    let text = |value: &Value| value.as_str().map(str::to_string);
    let locations: Vec<StockAtLocation> = listing["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|location| StockAtLocation {
            location_id: text(&location["id"]),
            available: location["inventory"].as_i64(),
            status: text(&location["status"]),
            ..StockAtLocation::default()
        })
        .collect();
    StockLevel {
        sku: sku.to_string(),
        title: text(&listing["product_title"]),
        quantity: total(
            locations
                .iter()
                .filter(|l| l.status.as_deref() != Some("DISABLED"))
                .map(|l| l.available),
        ),
        status: text(&listing["listing_status"]),
        product_id: text(&listing["product_id"]),
        listing_id: text(&listing["listing_id"]),
        locations,
        ..StockLevel::default()
    }
}

// ---------------------------------------------------------------------------
// Credentials and access token
// ---------------------------------------------------------------------------

/// One row of `flipkart_cred`, with the secrets decrypted.
struct Account {
    id: String,
    org_id: String,
    seller_id: String,
    app_id: String,
    app_secret: String,
    /// The stored access token, if it is still valid for a while.
    access_token: Option<String>,
    /// A refused token was already replaced once in this request.
    renewed: bool,
}

const TABLE: &str = "flipkart_cred";

/// The organization's Flipkart seller account this request is about.
async fn load_account(state: &AppState, tenant: &Tenant) -> Result<Account, ApiError> {
    let rows = flipkart_cred::Entity::find()
        .filter(flipkart_cred::Column::OrgId.eq(&tenant.org_id))
        .filter(flipkart_cred::Column::IsActive.eq(true))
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
        app_secret: keys.open(&row.app_secret_enc, aad("app_secret_enc"))?,
        access_token,
        id: row.id,
        org_id: row.org_id,
        seller_id: row.seller_id,
        app_id: row.app_id,
        renewed: false,
    })
}

/// The stored token while valid, else a new one (stored, sealed). One
/// request per account fetches it; the others wait and use it.
async fn access_token(state: &AppState, account: &Account) -> Result<String, ApiError> {
    if let Some(token) = &account.access_token {
        return Ok(token.clone());
    }
    let lock = token_lock(&format!("{TABLE}:{}", account.id));
    let _guard = lock.lock().await;
    let aad = Aad::new(&account.org_id, TABLE, &account.id, "access_token_enc");

    // Another request may have stored one while this one waited.
    let row = flipkart_cred::Entity::find_by_id(account.id.clone())
        .filter(flipkart_cred::Column::OrgId.eq(&account.org_id))
        .one(&state.db)
        .await?;
    if !account.renewed
        && let Some(row) = row
        && let Some(sealed) = &row.access_token_enc
        && still_valid(row.access_token_expires_at)
    {
        return state.config.keyring.open(sealed, aad);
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

    let lifetime_seconds = body["expires_in"].as_f64().unwrap_or(3600.0);
    flipkart_cred::Entity::update_many()
        .set(flipkart_cred::ActiveModel {
            access_token_enc: Set(Some(state.config.keyring.seal(token, aad)?)),
            access_token_expires_at: Set(Some(expiry_in(lifetime_seconds))),
            ..Default::default()
        })
        .filter(flipkart_cred::Column::Id.eq(&account.id))
        .filter(flipkart_cred::Column::OrgId.eq(&account.org_id))
        .exec(&state.db)
        .await?;

    Ok(token.to_string())
}

/// Forget a token Flipkart refused.
async fn clear_token(state: &AppState, account: &Account) {
    let cleared = flipkart_cred::Entity::update_many()
        .col_expr(
            flipkart_cred::Column::AccessTokenEnc,
            Expr::value(Option::<Vec<u8>>::None),
        )
        .col_expr(
            flipkart_cred::Column::AccessTokenExpiresAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(flipkart_cred::Column::Id.eq(&account.id))
        .filter(flipkart_cred::Column::OrgId.eq(&account.org_id))
        .exec(&state.db)
        .await;
    if let Err(err) = cleared {
        tracing::error!("{NAME}: could not clear the rejected token: {err}");
    }
}

fn api_error(status: StatusCode, body: &Value) -> ApiError {
    if status == StatusCode::UNAUTHORIZED {
        return upstream(
            NAME,
            "the access token was refused even after renewing it; check the app's credentials",
        );
    }
    let detail = ["message", "error_description", "error", "errorCode"]
        .iter()
        .find_map(|field| body[*field].as_str())
        .or_else(|| body["errors"][0]["message"].as_str())
        .unwrap_or("no message");
    upstream(NAME, format!("{detail} (HTTP {})", status.as_u16()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_details_url_lists_the_ids() {
        let ids = ["S1".to_string(), "S2".to_string()];
        assert_eq!(
            details_url("https://api.flipkart.net", &ids)
                .unwrap()
                .as_str(),
            "https://api.flipkart.net/sellers/v3/shipments/S1,S2"
        );
        // Anything odd in an ID is escaped, never a new path.
        let odd = ["../x?y".to_string()];
        assert_eq!(
            details_url("https://api.flipkart.net/", &odd)
                .unwrap()
                .as_str(),
            "https://api.flipkart.net/sellers/v3/shipments/..%2Fx%3Fy"
        );
    }

    #[test]
    fn details_are_attached_to_their_shipments() {
        let mut shipments = vec![json!({ "shipmentId": "S1" }), json!({ "shipmentId": "S2" })];
        attach(
            &mut shipments,
            vec![
                json!({ "shipmentId": "S2", "deliveryAddress": { "city": "Chennai" } }),
                json!({ "shipmentId": "S9" }),
            ],
            "details",
        );
        assert!(shipments[0].get("details").is_none());
        assert_eq!(
            shipments[1]["details"]["deliveryAddress"]["city"],
            "Chennai"
        );
    }

    #[test]
    fn a_listing_counts_its_enabled_locations() {
        let listing = json!({
            "product_id": "VESH1", "listing_id": "LSTVESH1", "product_title": "Vest",
            "listing_status": "ACTIVE",
            "locations": [
                { "id": "LOC1", "status": "ENABLED", "inventory": 9 },
                { "id": "LOC2", "status": "DISABLED", "inventory": 4 }
            ]
        });
        let level = stock_level("11223_Black_L", &listing);
        assert_eq!(level.quantity, Some(9));
        assert_eq!(level.product_id.as_deref(), Some("VESH1"));
        assert_eq!(level.listing_id.as_deref(), Some("LSTVESH1"));
        assert_eq!(level.status.as_deref(), Some("ACTIVE"));
        assert_eq!(level.locations.len(), 2);
    }
}
