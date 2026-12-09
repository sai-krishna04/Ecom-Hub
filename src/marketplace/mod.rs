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
pub mod stock;
pub mod summary;

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, Weak},
};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{Value, json};

use crate::{
    entities::{amazon_cred, flipkart_cred, shopify_cred},
    error::ApiError,
    state::AppState,
};

pub use http::{send, send_once};

/// Who is asking, and for which seller account.
#[derive(Clone, Debug)]
pub struct Tenant {
    /// The organization whose seller accounts may be used: never another's.
    pub org_id: String,
    /// The user asking (recorded in the request log, and as who connected).
    pub user_id: String,
    /// The seller account asked for (Amazon or Flipkart seller ID, Shopify
    /// store name or domain). Needed only when the organization has more
    /// than one account on the marketplace.
    pub seller: Option<String>,
}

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
    /// `false` if not everything could be fetched in one request (more pages
    /// than we fetch at once, the deadline, a failed part); the caller should
    /// ask for a shorter date range.
    pub complete: bool,
    /// The seller account the orders came from.
    pub seller_id: String,
    /// Parts that could not be had (invoices, returns...): the orders are
    /// answered without them, and these sentences say what is missing.
    pub warnings: Vec<String>,
}

/// The result of a fetch by order ID.
pub struct OrderLookup {
    /// `None` if the marketplace has no such order.
    pub order: Option<Value>,
    pub source: Source,
    /// The seller account that was searched.
    pub seller_id: String,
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

    /// Orders of one seller account placed between two dates (inclusive).
    pub async fn orders_by_date_range(
        self,
        state: &AppState,
        tenant: &Tenant,
        from_date: NaiveDate,
        to_date: NaiveDate,
    ) -> Result<OrderList, ApiError> {
        let fetch = async {
            match self {
                Self::Amazon => {
                    amazon::orders_by_date_range(state, tenant, from_date, to_date).await
                }
                Self::Flipkart => {
                    flipkart::orders_by_date_range(state, tenant, from_date, to_date).await
                }
                Self::Shopify => {
                    shopify::orders_by_date_range(state, tenant, from_date, to_date).await
                }
            }
        };
        let mut list = request_log::scope(tenant, "orders_by_date_range", fetch).await?;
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
            set_seller(order, &list.seller_id);
        }
        Ok(list)
    }

    /// One order of one seller account, looked up by the marketplace's order ID.
    pub async fn order_by_id(
        self,
        state: &AppState,
        tenant: &Tenant,
        order_id: &str,
    ) -> Result<OrderLookup, ApiError> {
        check_order_id(self, order_id)?;
        let fetch = async {
            match self {
                Self::Amazon => amazon::order_by_id(state, tenant, order_id).await,
                Self::Flipkart => flipkart::order_by_id(state, tenant, order_id).await,
                Self::Shopify => shopify::order_by_id(state, tenant, order_id).await,
            }
        };
        let mut lookup = request_log::scope(tenant, "order_by_id", fetch).await?;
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
            set_seller(order, &lookup.seller_id);
        }
        Ok(lookup)
    }
}

impl Marketplace {
    /// The stock one seller account's listings show (see `stock`).
    pub async fn stock(
        self,
        state: &AppState,
        tenant: &Tenant,
        query: &stock::StockQuery,
    ) -> Result<stock::StockPage, ApiError> {
        let fetch = async {
            match self {
                Self::Amazon => amazon::stock(state, tenant, query).await,
                Self::Flipkart => flipkart::stock(state, tenant, query).await,
                Self::Shopify => shopify::stock(state, tenant, query).await,
            }
        };
        request_log::scope(tenant, "stock", fetch).await
    }
}

/// An order ID as each marketplace writes them. Checked before anything is
/// sent: a comma would make Flipkart look up several orders at once, and a
/// slash or dots could change the path of an Amazon request.
fn check_order_id(marketplace: Marketplace, order_id: &str) -> Result<(), ApiError> {
    let id = order_id.trim();
    let valid = match marketplace {
        // 405-1234567-1234567, or the sandbox's TEST_CASE_200 style IDs.
        Marketplace::Amazon => {
            (3..=40).contains(&id.len())
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        }
        // OD123456789012345678 (letters and digits only).
        Marketplace::Flipkart => {
            (3..=40).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric())
        }
        // The order's name; checked by the Shopify module (it travels as a
        // GraphQL variable, never in a path).
        Marketplace::Shopify => true,
    };
    if valid {
        Ok(())
    } else {
        Err(ApiError::BadRequest(format!(
            "{order_id:?} is not a {} order ID",
            marketplace.code()
        )))
    }
}

/// Pick the seller account a request is about from the organization's
/// active accounts on one marketplace.
pub(crate) fn choose<T>(
    marketplace: &str,
    accounts: Vec<T>,
    seller_of: impl Fn(&T) -> String,
    wanted: Option<&str>,
) -> Result<T, ApiError> {
    if let Some(asked) = wanted.map(str::trim).filter(|w| !w.is_empty()) {
        let wanted = seller_label(asked);
        return accounts
            .into_iter()
            .find(|account| seller_of(account).eq_ignore_ascii_case(&wanted))
            .ok_or_else(|| {
                // As the caller wrote it (the comparison ignores case).
                ApiError::NotConnected(format!(
                    "{marketplace}: seller {asked} is not connected for this organization"
                ))
            });
    }
    match accounts.len() {
        0 => Err(not_connected(marketplace)),
        1 => Ok(accounts.into_iter().next().expect("one account")),
        _ => {
            let names: Vec<String> = accounts.iter().map(&seller_of).collect();
            Err(ApiError::BadRequest(format!(
                "this organization has {} {marketplace} seller accounts ({}); say which one \
                 with seller_id",
                names.len(),
                names.join(", ")
            )))
        }
    }
}

/// A seller as answers name it: the seller ID, or for Shopify the store's
/// name (4967a2-2 for 4967a2-2.myshopify.com).
pub(crate) fn seller_label(seller: &str) -> String {
    seller
        .trim()
        .to_lowercase()
        .trim_start_matches("https://")
        .trim_end_matches('/')
        .trim_end_matches(".myshopify.com")
        .to_string()
}

/// One connected seller account, as `GET /api/sellers` lists it.
pub async fn sellers(state: &AppState, org_id: &str) -> Result<Vec<Value>, ApiError> {
    let amazon = amazon_cred::Entity::find()
        .filter(amazon_cred::Column::OrgId.eq(org_id))
        .filter(amazon_cred::Column::IsActive.eq(true))
        .order_by_asc(amazon_cred::Column::Id)
        .all(&state.db)
        .await?;
    let flipkart = flipkart_cred::Entity::find()
        .filter(flipkart_cred::Column::OrgId.eq(org_id))
        .filter(flipkart_cred::Column::IsActive.eq(true))
        .order_by_asc(flipkart_cred::Column::Id)
        .all(&state.db)
        .await?;
    let shopify = shopify_cred::Entity::find()
        .filter(shopify_cred::Column::OrgId.eq(org_id))
        .filter(shopify_cred::Column::IsActive.eq(true))
        .order_by_asc(shopify_cred::Column::Id)
        .all(&state.db)
        .await?;

    let mut list = Vec::new();
    for row in amazon {
        list.push(json!({
            "marketplace": "amazon", "seller_id": row.seller_id, "account_id": row.id,
            "region": row.region, "connected_at": row.created_at, "status": "authorized",
        }));
    }
    for row in flipkart {
        list.push(json!({
            "marketplace": "flipkart", "seller_id": row.seller_id, "account_id": row.id,
            "connected_at": row.created_at, "status": "authorized",
        }));
    }
    for row in shopify {
        list.push(json!({
            "marketplace": "shopify", "seller_id": seller_label(&row.shop_domain),
            "shop": row.shop_domain, "account_id": row.id, "connected_at": row.created_at,
            "status": row.auth_status, "mock": row.is_mock,
        }));
    }
    Ok(list)
}

/// Put the seller ID on an order (JSON in the common format).
fn set_seller(order: &mut Value, seller: &str) {
    let seller = seller_label(seller);
    if let Some(map) = order.as_object_mut() {
        map.insert(
            "seller_id".to_string(),
            if seller.is_empty() {
                Value::Null
            } else {
                Value::from(seller)
            },
        );
    }
}

/// A common order as the JSON the API sends.
fn json(order: order::CommonOrder) -> Value {
    serde_json::to_value(order).expect("a common order is plain data")
}

/// One lock per seller account and kind of token, so that requests in this
/// process never fetch the same new access token at once (a thundering herd
/// against the marketplace's token endpoint, and for Shopify a refresh token
/// spent twice). The map holds only weak references: an entry lives only
/// while a request holds its lock, so the map never grows without bound.
pub(crate) fn token_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Default::default);
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
        return lock;
    }
    if locks.len() >= 256 {
        locks.retain(|_, lock| lock.strong_count() > 0);
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key.to_string(), Arc::downgrade(&lock));
    lock
}

/// Whether a stored token is still good for a while (it will not expire
/// mid-request).
pub(crate) fn still_valid(expires_at: Option<DateTime<Utc>>) -> bool {
    expires_at.is_some_and(|at| at > Utc::now() + chrono::Duration::minutes(5))
}

/// The expiry of a token that lasts `seconds` from now, clamped to sense.
pub(crate) fn expiry_in(seconds: f64) -> DateTime<Utc> {
    let seconds = if seconds.is_finite() {
        seconds.clamp(60.0, 400.0 * 86400.0)
    } else {
        3600.0
    };
    Utc::now() + chrono::Duration::seconds(seconds as i64)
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

/// 23:59:59.999 on that day in India: the last millisecond, so that an order
/// placed during the day's last second is not lost between two days.
fn day_end(date: NaiveDate) -> DateTime<FixedOffset> {
    let last_second = NaiveTime::from_hms_milli_opt(23, 59, 59, 999).expect("valid time");
    ist()
        .from_local_datetime(&date.and_time(last_second))
        .single()
        .expect("a fixed offset has no ambiguous times")
}

/// "2026-11-19T18:30:00.000Z": the same instant written in UTC.
fn utc_text(time: DateTime<FixedOffset>) -> String {
    time.with_timezone(&Utc)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// HTTP helpers shared by the marketplace modules.
// ---------------------------------------------------------------------------

/// The error for an organization with no account on this marketplace.
fn not_connected(marketplace: &str) -> ApiError {
    ApiError::NotConnected(format!(
        "{marketplace} is not connected for this organization. Connect it on the server \
         with: marketplace-middleware connect {marketplace} (followed by a user's email)"
    ))
}

/// An error to send back to Frappe when the marketplace itself failed.
fn upstream(marketplace: &str, reason: impl std::fmt::Display) -> ApiError {
    ApiError::Upstream(format!("{marketplace}: {reason}"))
}

#[cfg(test)]
mod tenancy_tests {
    use super::*;

    #[test]
    fn the_seller_asked_for_is_chosen_and_never_guessed() {
        let accounts = vec!["A1".to_string(), "A2".to_string()];
        let label = |a: &String| a.clone();
        assert_eq!(
            choose("amazon", accounts.clone(), label, Some("a2")).unwrap(),
            "A2"
        );
        // Two accounts and none named: refused, listing both.
        let refused = choose("amazon", accounts.clone(), label, None).unwrap_err();
        assert!(refused.parts().1.contains("A1, A2"));
        // One not of this organization: not connected.
        assert!(matches!(
            choose("amazon", accounts, label, Some("A9")),
            Err(ApiError::NotConnected(_))
        ));
        // One account: chosen without being named.
        assert_eq!(
            choose("amazon", vec!["A1".to_string()], label, None).unwrap(),
            "A1"
        );
        assert!(matches!(
            choose("amazon", Vec::<String>::new(), label, None),
            Err(ApiError::NotConnected(_))
        ));
    }

    #[test]
    fn shopify_stores_are_named_by_store_name_or_domain() {
        assert_eq!(seller_label("4967A2-2.myshopify.com"), "4967a2-2");
        assert_eq!(seller_label("https://shop-x.myshopify.com/"), "shop-x");
        assert_eq!(seller_label(" A20Z5SWVBVGY72 "), "a20z5swvbvgy72");
        let stores = vec![
            "s1.myshopify.com".to_string(),
            "s2.myshopify.com".to_string(),
        ];
        let chosen = choose(
            "shopify",
            stores,
            |s| seller_label(s),
            Some("S2.myshopify.com"),
        );
        assert_eq!(chosen.unwrap(), "s2.myshopify.com");
    }

    #[test]
    fn order_ids_are_checked_before_anything_is_sent() {
        assert!(check_order_id(Marketplace::Amazon, "405-1234567-1234567").is_ok());
        assert!(check_order_id(Marketplace::Amazon, "%2e%2e").is_err());
        assert!(check_order_id(Marketplace::Amazon, "../x").is_err());
        assert!(check_order_id(Marketplace::Flipkart, "OD1234567890").is_ok());
        assert!(check_order_id(Marketplace::Flipkart, "OD1,OD2").is_err());
        assert!(check_order_id(Marketplace::Shopify, "#1001").is_ok());
    }

    #[test]
    fn token_locks_are_shared_while_held_and_then_forgotten() {
        let first = token_lock("amazon:a-01");
        let again = token_lock("amazon:a-01");
        assert!(Arc::ptr_eq(&first, &again));
        drop((first, again));
        let fresh = token_lock("amazon:a-01");
        assert_eq!(Arc::strong_count(&fresh), 1);
    }

    #[test]
    fn a_day_ends_at_its_last_millisecond() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        assert_eq!(utc_text(day_end(day)), "2026-12-09T18:29:59.999Z");
        assert_eq!(utc_text(day_start(day)), "2026-12-08T18:30:00.000Z");
    }
}
