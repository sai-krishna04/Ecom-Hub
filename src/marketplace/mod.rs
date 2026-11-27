//! One module per marketplace, plus the `Marketplace` type that picks between
//! them. The API handlers only talk to this module, never to a marketplace
//! module directly.
//!
//! Every marketplace module works the same way:
//!
//! 1. Load the user's credentials for that marketplace from the database.
//! 2. No credentials stored yet  -> "not connected" error.
//! 3. Credentials stored         -> get an access token and call the real API.
//!
//! The modules fetch orders in each marketplace's own format; `Marketplace`
//! converts them to the common OMS format (`order`) with each marketplace's
//! `convert` module, so every answer has the same shape.

pub mod amazon;
pub mod flipkart;
pub mod order;
pub mod shopify;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use reqwest::{RequestBuilder, StatusCode};
use serde_json::Value;

use crate::{error::ApiError, state::AppState};

/// Where the orders in an answer came from.
#[derive(Clone, Copy)]
pub enum Source {
    /// The marketplace's practice API, which returns mock orders.
    Sandbox,
    /// The marketplace's real API.
    Live,
}

/// The result of a date-range fetch.
pub struct OrderList {
    pub orders: Vec<Value>,
    pub source: Source,
    /// `false` if the marketplace had more pages than we are willing to fetch
    /// in one request; the caller should ask for a shorter date range.
    pub complete: bool,
}

/// The result of a fetch by order ID.
pub struct OrderLookup {
    /// `None` if the marketplace has no such order.
    pub order: Option<Value>,
    pub source: Source,
}

#[derive(Clone, Copy)]
pub enum Marketplace {
    Amazon,
    Flipkart,
    Shopify,
}

impl Marketplace {
    /// Read the `marketplace` request parameter; anything unknown is a 400.
    pub fn parse(code: Option<&str>) -> Result<Self, ApiError> {
        match code.map(str::trim) {
            Some("amazon") => Ok(Self::Amazon),
            Some("flipkart") => Ok(Self::Flipkart),
            Some("shopify") => Ok(Self::Shopify),
            _ => Err(ApiError::BadRequest(
                "marketplace must be one of: amazon, flipkart, shopify".to_string(),
            )),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Amazon => "amazon",
            Self::Flipkart => "flipkart",
            Self::Shopify => "shopify",
        }
    }

    /// Orders of one user placed between two dates (inclusive).
    pub async fn orders_by_date_range(
        self,
        state: &AppState,
        user_id: &str,
        from_date: NaiveDate,
        to_date: NaiveDate,
    ) -> Result<OrderList, ApiError> {
        let mut list = match self {
            Self::Amazon => amazon::orders_by_date_range(state, user_id, from_date, to_date).await,
            Self::Flipkart => {
                flipkart::orders_by_date_range(state, user_id, from_date, to_date).await
            }
            Self::Shopify => {
                shopify::orders_by_date_range(state, user_id, from_date, to_date).await
            }
        }?;
        list.orders = match self {
            Self::Amazon => list
                .orders
                .iter()
                .map(amazon::convert::to_common)
                .map(json)
                .collect(),
            // Shipments, grouped into orders.
            Self::Flipkart => flipkart::convert::to_common(&list.orders)
                .into_iter()
                .map(json)
                .collect(),
            Self::Shopify => list
                .orders
                .iter()
                .map(shopify::convert::to_common)
                .map(json)
                .collect(),
        };
        Ok(list)
    }

    /// One order of one user, looked up by the marketplace's order ID.
    pub async fn order_by_id(
        self,
        state: &AppState,
        user_id: &str,
        order_id: &str,
    ) -> Result<OrderLookup, ApiError> {
        let mut lookup = match self {
            Self::Amazon => amazon::order_by_id(state, user_id, order_id).await,
            Self::Flipkart => flipkart::order_by_id(state, user_id, order_id).await,
            Self::Shopify => shopify::order_by_id(state, user_id, order_id).await,
        }?;
        lookup.order = lookup.order.and_then(|raw| match self {
            Self::Amazon => Some(json(amazon::convert::to_common(&raw))),
            // { orderId, shipments: [...] }: the order this ID names.
            Self::Flipkart => {
                let shipments = raw["shipments"].as_array().cloned().unwrap_or_default();
                let mut orders = flipkart::convert::to_common(&shipments);
                let wanted = orders.iter().position(|order| order.order_id == order_id);
                wanted
                    .or((!orders.is_empty()).then_some(0))
                    .map(|index| json(orders.swap_remove(index)))
            }
            Self::Shopify => Some(json(shopify::convert::to_common(&raw))),
        });
        Ok(lookup)
    }
}

/// A common order as the JSON the API sends.
fn json(order: order::CommonOrder) -> Value {
    serde_json::to_value(order).expect("a common order is plain data")
}

// ---------------------------------------------------------------------------
// Dates. A requested date such as 2026-11-20 means that calendar day in India.
// ---------------------------------------------------------------------------

/// Indian Standard Time, UTC+05:30.
fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("valid offset")
}

/// 00:00:00 on that day in India.
fn day_start(date: NaiveDate) -> DateTime<FixedOffset> {
    ist()
        .from_local_datetime(&date.and_time(NaiveTime::MIN))
        .single()
        .expect("a fixed offset has no ambiguous times")
}

/// 23:59:59 on that day in India.
fn day_end(date: NaiveDate) -> DateTime<FixedOffset> {
    let last_second = NaiveTime::from_hms_opt(23, 59, 59).expect("valid time");
    ist()
        .from_local_datetime(&date.and_time(last_second))
        .single()
        .expect("a fixed offset has no ambiguous times")
}

/// "2026-11-19T18:30:00Z": the same instant written in UTC.
fn utc_text(time: DateTime<FixedOffset>) -> String {
    time.with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

// ---------------------------------------------------------------------------
// HTTP helpers shared by the marketplace modules.
// ---------------------------------------------------------------------------

/// Send a request and return the status with the body parsed as JSON
/// (`Value::Null` if the body is empty or not JSON).
async fn send(marketplace: &str, request: RequestBuilder) -> Result<(StatusCode, Value), ApiError> {
    // A failure to connect (for example a brief DNS or network drop) means
    // the request never reached the marketplace, so it is safe to try once more.
    let second_try = request.try_clone();
    let mut result = request.send().await;
    if let (Err(err), Some(second_try)) = (&result, second_try)
        && err.is_connect()
    {
        tracing::warn!("{marketplace}: could not connect, trying once more");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        result = second_try.send().await;
    }

    let response = result.map_err(|err| {
        // `without_url`: a URL can carry identifiers we do not want in logs.
        tracing::error!(
            "{marketplace}: request failed: {}",
            describe(&err.without_url())
        );
        upstream(marketplace, "could not reach the marketplace")
    })?;
    let status = response.status();
    let text = response.text().await.map_err(|err| {
        tracing::error!(
            "{marketplace}: reading the response failed: {}",
            err.without_url()
        );
        upstream(marketplace, "the marketplace sent an unreadable response")
    })?;
    Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)))
}

/// An error with its underlying causes ("error sending request: timed out"),
/// because the first line alone rarely says what went wrong.
fn describe(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut cause = err.source();
    while let Some(inner) = cause {
        text.push_str(&format!(": {inner}"));
        cause = inner.source();
    }
    text
}

/// The error for a user who has stored no credentials for this marketplace.
fn not_connected(marketplace: &str) -> ApiError {
    ApiError::NotConnected(format!(
        "{marketplace} is not connected for this user. Connect it on the server with: \
         marketplace-middleware connect {marketplace} (followed by the user's email)"
    ))
}

/// An error to send back to Frappe when the marketplace itself failed.
fn upstream(marketplace: &str, reason: impl std::fmt::Display) -> ApiError {
    ApiError::Upstream(format!("{marketplace}: {reason}"))
}
