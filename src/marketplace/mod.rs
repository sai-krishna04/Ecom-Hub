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
pub mod http;
pub mod order;
pub mod request_log;
pub mod shopify;
pub mod summary;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use serde_json::Value;

use crate::{error::ApiError, state::AppState};

pub use http::{send, send_once};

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
        let fetch = async {
            match self {
                Self::Amazon => {
                    amazon::orders_by_date_range(state, user_id, from_date, to_date).await
                }
                Self::Flipkart => {
                    flipkart::orders_by_date_range(state, user_id, from_date, to_date).await
                }
                Self::Shopify => {
                    shopify::orders_by_date_range(state, user_id, from_date, to_date).await
                }
            }
        };
        let mut list = request_log::scope(user_id, "orders_by_date_range", fetch).await?;
        let seller = self.seller_id(state, user_id).await;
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
        for order in &mut list.orders {
            set_seller(order, seller.as_deref());
        }
        Ok(list)
    }

    /// One order of one user, looked up by the marketplace's order ID.
    pub async fn order_by_id(
        self,
        state: &AppState,
        user_id: &str,
        order_id: &str,
    ) -> Result<OrderLookup, ApiError> {
        let fetch = async {
            match self {
                Self::Amazon => amazon::order_by_id(state, user_id, order_id).await,
                Self::Flipkart => flipkart::order_by_id(state, user_id, order_id).await,
                Self::Shopify => shopify::order_by_id(state, user_id, order_id).await,
            }
        };
        let mut lookup = request_log::scope(user_id, "order_by_id", fetch).await?;
        lookup.order = lookup.order.and_then(|raw| match self {
            Self::Amazon => Some(json(amazon::convert::to_common(&raw))),
            // { orderId, shipments: [...] }: the order this ID names.
            Self::Flipkart => {
                let shipments = raw["shipments"].as_array().cloned().unwrap_or_default();
                let mut orders = flipkart::convert::to_common(&shipments);
                // Only the order asked for: never a different order that
                // happened to share a shipment with it.
                let wanted = orders.iter().position(|order| order.order_id == order_id);
                wanted.map(|index| json(orders.swap_remove(index)))
            }
            Self::Shopify => Some(json(shopify::convert::to_common(&raw))),
        });
        if let Some(order) = lookup.order.as_mut() {
            set_seller(order, self.seller_id(state, user_id).await.as_deref());
        }
        Ok(lookup)
    }

    /// The seller account the user's orders come from: Amazon's seller ID
    /// (merchant token), Flipkart's seller ID, or the Shopify store's name
    /// (4967a2-2 for 4967a2-2.myshopify.com). `None` if it is not stored.
    async fn seller_id(self, state: &AppState, user_id: &str) -> Option<String> {
        let sql = match self {
            Self::Amazon => "SELECT seller_id FROM amazon_cred WHERE user_id = $1 AND is_active",
            Self::Flipkart => {
                "SELECT seller_id FROM flipkart_cred WHERE user_id = $1 AND is_active"
            }
            Self::Shopify => {
                "SELECT shop_domain FROM shopify_cred WHERE user_id = $1 AND is_active"
            }
        };
        let value: Option<String> = sqlx::query_scalar(sql)
            .bind(user_id)
            .fetch_optional(&state.db_pool)
            .await
            .map_err(|err| tracing::warn!("{}: could not read the seller ID: {err}", self.code()))
            .ok()
            .flatten();
        let value = value?.trim().trim_end_matches(".myshopify.com").to_string();
        (!value.is_empty()).then_some(value)
    }
}

/// Put the seller ID on an order (JSON in the common format).
fn set_seller(order: &mut Value, seller: Option<&str>) {
    if let Some(map) = order.as_object_mut() {
        map.insert(
            "seller_id".to_string(),
            seller.map_or(Value::Null, Value::from),
        );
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
