//! The common OMS order format: one shape for an order, whichever marketplace
//! it came from. Each marketplace has a `convert` module that turns its own
//! format into this; the API answers only in this format.
//!
//! Conventions:
//! - Amounts are decimal text with two decimals ("1499.00"), in `currency`.
//!   They are computed in whole paise/cents, never in floating point.
//! - Times are ISO 8601 in UTC ("2026-11-20T06:15:00Z").
//! - A field the marketplace does not provide is `null` (or an empty list);
//!   nothing is guessed.
//! - `raw` holds the order exactly as the marketplace sent it.
//! - Every marketplace fills the same fields, as far as it has the data; the
//!   UI can show any order without knowing where it came from.

use chrono::{DateTime, FixedOffset, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct CommonOrder {
    /// "amazon", "flipkart" or "shopify".
    pub marketplace: &'static str,
    /// The seller account the order belongs to (Amazon or Flipkart seller
    /// ID, Shopify store name); filled in after conversion.
    pub seller_id: Option<String>,
    /// The ID the seller sees, and the one `GET /api/orders/{order_id}` takes.
    pub order_id: String,
    /// The marketplace's internal ID, if it differs from `order_id`.
    pub marketplace_order_id: Option<String>,
    /// The same for every marketplace (see `Status`).
    pub status: Status,
    /// The marketplace's own status word, e.g. "READY_TO_DISPATCH", "SHIPPED".
    pub marketplace_status: Option<String>,
    /// Lower-case marketplace words: "paid", "pending", "refunded", ...
    pub payment_status: Option<String>,
    /// "cod" or "prepaid", where the marketplace says.
    pub payment_method: Option<String>,
    pub fulfillment_status: Option<String>,
    /// Where the order's parcels are, the same words for every marketplace
    /// (see `ShipmentState`): the one needing attention first, else the
    /// one furthest behind.
    pub shipment_status: ShipmentState,
    pub ordered_at: Option<String>,
    pub updated_at: Option<String>,
    pub cancelled_at: Option<String>,
    /// When the order was archived/closed (Shopify).
    pub closed_at: Option<String>,
    pub cancel_reason: Option<String>,
    /// Who the order goes to: the name on the delivery address, else the
    /// buyer's. Only if the marketplace shares it.
    pub customer: Option<String>,
    /// The name on the buyer's marketplace account: who placed the order.
    /// It differs from `customer` when the order goes to someone else (a
    /// gift). Only if the marketplace shares it.
    pub account_name: Option<String>,
    /// The buyer's e-mail. Amazon gives a masked relay address.
    pub email: Option<String>,
    /// The buyer's phone (or the delivery contact number).
    pub phone: Option<String>,
    /// The buyer's tax registration number (GSTIN, VAT ID), for business orders.
    pub buyer_tax_id: Option<String>,
    /// Where the order goes, without street or phone.
    pub ship_to: Option<Place>,
    /// The full delivery address.
    pub shipping_address: Option<Address>,
    pub billing_address: Option<Address>,
    /// Where it ships from: the seller's warehouses or store locations,
    /// several if parts ship from different places. Empty if the marketplace
    /// does not say (yet).
    pub ship_from: Vec<Location>,
    pub currency: Option<String>,
    pub subtotal: Option<String>,
    pub discount: Option<String>,
    pub shipping: Option<String>,
    pub tax: Option<String>,
    pub total: Option<String>,
    /// What has been refunded so far.
    pub refunded: Option<String>,
    /// `true` if the item prices already include tax.
    pub taxes_included: Option<bool>,
    /// The payment methods used, as the marketplace names them
    /// ("Cash on Delivery (COD)", "Razorpay", ...).
    pub payment_methods: Vec<String>,
    pub discounts: Vec<Discount>,
    pub tax_lines: Vec<TaxLine>,
    pub shipping_lines: Vec<ShippingLine>,
    pub refunds: Vec<Refund>,
    /// Payment transactions (sale, capture, refund...), when the marketplace
    /// sends them (Shopify).
    pub transactions: Vec<Transaction>,
    pub invoice: Option<Invoice>,
    pub items: Vec<CommonOrderItem>,
    /// `false` if the order has more items than were fetched.
    pub items_complete: bool,
    pub fulfillment: Fulfillment,
    /// Parcels or shipments, with tracking where known.
    pub shipments: Vec<Shipment>,
    /// Marketplace programmes the order belongs to, e.g. "PRIME".
    pub programs: Vec<String>,
    pub tags: Vec<String>,
    /// The buyer's or seller's note on the order.
    pub note: Option<String>,
    /// Any other name/value details the marketplace attaches (Shopify
    /// custom attributes, Amazon order aliases, ...).
    pub attributes: Vec<Attribute>,
    /// A test order, not a real sale.
    pub test: bool,
    pub raw: Value,
}

/// Where an order stands, the same words for every marketplace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Not yet confirmed (for example payment pending at Amazon).
    Pending,
    /// Confirmed, nothing shipped yet.
    #[default]
    Open,
    PartiallyFulfilled,
    /// Everything shipped or delivered.
    Fulfilled,
    Cancelled,
    Returned,
}

/// Where a parcel is, the same words for every marketplace. The
/// marketplace's own word stays in the shipment's `status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShipmentState {
    /// Confirmed, not packed yet.
    NotShipped,
    /// Packed or labelled, waiting for the courier.
    ReadyToShip,
    /// Handed to the courier, on its way.
    InTransit,
    OutForDelivery,
    Delivered,
    /// A delivery attempt failed (it may be tried again), or the buyer
    /// refused the parcel.
    DeliveryFailed,
    /// The buyer asked to return it.
    ReturnRequested,
    /// On its way back to the seller (a buyer return or an RTO).
    Returning,
    /// Back with the seller.
    Returned,
    Cancelled,
    /// Lost or damaged in transit.
    Lost,
    /// The marketplace gave a word this app does not know (see `status`),
    /// or nothing at all.
    #[default]
    Unknown,
}

impl ShipmentState {
    /// The order's shipment status from its shipments' states. A state that
    /// needs the seller's attention wins (lost, failed delivery, a return);
    /// otherwise the shipment furthest behind. Cancelled shipments count
    /// only when nothing else is left. While the order still has unshipped
    /// items (`order` open or partly fulfilled), it is not shipped yet.
    pub fn overall(states: &[ShipmentState], order: Status) -> ShipmentState {
        use ShipmentState::*;
        let live: Vec<ShipmentState> = states.iter().copied().filter(|s| *s != Cancelled).collect();
        if live.is_empty() {
            return match order {
                Status::Cancelled => Cancelled,
                Status::Returned => Returned,
                _ if !states.is_empty() => Cancelled,
                Status::Pending | Status::Open | Status::PartiallyFulfilled => NotShipped,
                Status::Fulfilled => Unknown,
            };
        }
        for urgent in [Lost, DeliveryFailed, Returning, ReturnRequested, Returned] {
            if live.contains(&urgent) {
                return urgent;
            }
        }
        let unshipped = matches!(
            order,
            Status::Pending | Status::Open | Status::PartiallyFulfilled
        );
        [
            NotShipped,
            ReadyToShip,
            InTransit,
            OutForDelivery,
            Delivered,
        ]
        .into_iter()
        .find(|step| live.contains(step) || (unshipped && *step == NotShipped))
        .unwrap_or(Unknown)
    }
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct CommonOrderItem {
    pub item_id: Option<String>,
    pub sku: Option<String>,
    /// The full name as the buyer saw it, with the variant.
    pub title: Option<String>,
    /// The variant alone, e.g. "Black / M".
    pub variant: Option<String>,
    /// The marketplace's product ID (Shopify product, Flipkart FSN).
    pub product_id: Option<String>,
    pub variant_id: Option<String>,
    /// The marketplace listing (Amazon ASIN, Flipkart listing ID).
    pub listing_id: Option<String>,
    pub vendor: Option<String>,
    pub image_url: Option<String>,
    /// HSN code for GST, where given.
    pub hsn_code: Option<String>,
    /// e.g. "New", for marketplaces that sell used items too.
    pub condition: Option<String>,
    /// Units still on the order: refunded units and units removed by an order
    /// edit are not counted, where the marketplace says so.
    pub quantity: i64,
    /// Units originally ordered.
    pub ordered_quantity: i64,
    /// Units already shipped, where the marketplace says.
    pub fulfilled_quantity: Option<i64>,
    pub unit_price: Option<String>,
    /// What this line comes to.
    pub line_total: Option<String>,
    /// Discount on this line.
    pub discount: Option<String>,
    /// Tax on this line.
    pub tax: Option<String>,
    /// Shipping charged for this line (Flipkart, Amazon).
    pub shipping: Option<String>,
    pub tax_lines: Vec<TaxLine>,
    pub gift_message: Option<String>,
    /// The marketplace's status for this line, where it has one per line.
    pub status: Option<String>,
    pub cancel_reason: Option<String>,
    pub attributes: Vec<Attribute>,
}

/// A full postal address. Street, phone and names are personal data: they
/// are only present where the marketplace gives them to the app.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Address {
    pub name: Option<String>,
    pub company: Option<String>,
    pub line1: Option<String>,
    pub line2: Option<String>,
    pub line3: Option<String>,
    pub landmark: Option<String>,
    pub district: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    /// e.g. "TN".
    pub state_code: Option<String>,
    pub postal_code: Option<String>,
    /// ISO country code, e.g. "IN".
    pub country: Option<String>,
    pub phone: Option<String>,
    /// "residential" or "commercial", where the marketplace says.
    pub kind: Option<String>,
}

impl Address {
    /// `None` if nothing about the address is known.
    pub fn known(self) -> Option<Self> {
        (self != Self::default()).then_some(self)
    }

    /// The town-level part, for `ship_to`.
    pub fn place(&self) -> Option<Place> {
        let place = Place {
            city: self.city.clone(),
            state: self.state.clone(),
            postal_code: self.postal_code.clone(),
            country: self.country.clone(),
        };
        (place != Place::default()).then_some(place)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Discount {
    /// The code the buyer entered, or the promotion ID.
    pub code: Option<String>,
    pub title: Option<String>,
    /// "code", "automatic", "manual", "script", "promotion".
    pub kind: Option<String>,
    /// A fixed amount off, where the discount is one.
    pub amount: Option<String>,
    /// A percentage off, where the discount is one.
    pub percentage: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TaxLine {
    /// e.g. "IGST", "CGST", "VAT".
    pub title: Option<String>,
    /// The rate as a percentage, e.g. 5.0 for 5%.
    pub rate_percent: Option<f64>,
    pub amount: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ShippingLine {
    /// The shipping method the buyer chose, e.g. "Standard".
    pub title: Option<String>,
    pub code: Option<String>,
    pub carrier: Option<String>,
    pub price: Option<String>,
    /// After shipping discounts.
    pub discounted_price: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Refund {
    pub refund_id: Option<String>,
    pub refunded_at: Option<String>,
    pub amount: Option<String>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Transaction {
    pub transaction_id: Option<String>,
    /// sale, authorization, capture, refund, void ... in lower case.
    pub kind: Option<String>,
    /// success, pending, failure, error ... in lower case.
    pub status: Option<String>,
    pub amount: Option<String>,
    /// The payment gateway or method.
    pub method: Option<String>,
    pub at: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Invoice {
    pub number: Option<String>,
    pub date: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Attribute {
    pub name: String,
    pub value: Option<String>,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Place {
    pub city: Option<String>,
    pub state: Option<String>,
    pub postal_code: Option<String>,
    pub country: Option<String>,
}

/// A place the seller ships from. Each marketplace gives what it has: an ID
/// (Flipkart), a named address (Amazon), or both (Shopify).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Location {
    /// The marketplace's ID for the place, e.g. Flipkart's "LOC123".
    pub location_id: Option<String>,
    pub name: Option<String>,
    pub city: Option<String>,
    pub state: Option<String>,
    pub postal_code: Option<String>,
    pub country: Option<String>,
}

impl Location {
    /// `None` if nothing about the place is known.
    pub fn known(self) -> Option<Self> {
        (self != Self::default()).then_some(self)
    }

    fn same_place(&self, other: &Self) -> bool {
        match (&self.location_id, &other.location_id) {
            (Some(a), Some(b)) => a == b,
            _ => self == other,
        }
    }
}

/// The distinct places in `locations`, in the order they first appear. Two
/// entries with the same ID are one place.
pub fn distinct_locations(locations: impl IntoIterator<Item = Location>) -> Vec<Location> {
    let mut out: Vec<Location> = Vec::new();
    for location in locations {
        if !out.iter().any(|known| known.same_place(&location)) {
            out.push(location);
        }
    }
    out
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Fulfillment {
    /// Where it was sold, e.g. "Amazon.in".
    pub channel: Option<String>,
    /// Who ships it, e.g. "merchant", "amazon".
    pub fulfilled_by: Option<String>,
    pub service_level: Option<String>,
    pub dispatch_after: Option<String>,
    /// The latest time to hand it to the carrier.
    pub ship_by: Option<String>,
    /// The latest promised delivery time.
    pub deliver_by: Option<String>,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Shipment {
    pub shipment_id: Option<String>,
    /// The shipment's own name or number, e.g. "1001-F1".
    pub name: Option<String>,
    pub carrier: Option<String>,
    /// The carrier's service, e.g. "DPD Next Day Delivery".
    pub service: Option<String>,
    pub tracking_number: Option<String>,
    pub tracking_url: Option<String>,
    /// The marketplace's own word for where the parcel is, e.g.
    /// "PICKED_UP", "READY_TO_DISPATCH", "ATTEMPTED_DELIVERY".
    pub status: Option<String>,
    /// The same in common words (see `ShipmentState`).
    pub state: ShipmentState,
    pub shipped_at: Option<String>,
    pub in_transit_at: Option<String>,
    pub delivered_at: Option<String>,
    pub estimated_delivery_at: Option<String>,
    /// Which items, and how many of each, are in this shipment.
    pub items: Vec<ShipmentItem>,
    /// Where this shipment leaves from.
    pub ship_from: Option<Location>,
    /// This shipment's own invoice, where each shipment is invoiced
    /// separately (Flipkart). The order's `invoice` is the first of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invoice: Option<Invoice>,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct ShipmentItem {
    pub item_id: Option<String>,
    pub quantity: Option<i64>,
}

// ---------------------------------------------------------------------------
// Helpers for the converters
// ---------------------------------------------------------------------------

/// A string field, `None` if missing or empty.
pub fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

pub fn lower(value: &Value) -> Option<String> {
    text(value).map(|text| text.to_lowercase())
}

/// A list of strings, empty entries dropped.
pub fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(text)
        .collect()
}

/// Name/value pairs from a list of objects, e.g. `[{key, value}]`.
pub fn attributes(value: &Value, name: &str, val: &str) -> Vec<Attribute> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            Some(Attribute {
                name: text(&pair[name])?,
                value: text(&pair[val]).or_else(|| {
                    // Non-text values are passed on as their JSON text.
                    (!pair[val].is_null()).then(|| pair[val].to_string())
                }),
            })
        })
        .collect()
}

/// An amount in hundredths (paise, cents), from "1499.5", "1499.00", 1499.5
/// or 1499. `None` if it is not a number with at most two decimals.
pub fn cents(value: &Value) -> Option<i64> {
    let text = match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(number) => number.to_string(),
        _ => return None,
    };
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.as_str()),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    // A float such as 349.90000000000003 still means 349.90.
    let fraction = fraction.trim_end_matches('0');
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let fraction = match fraction.len() {
        0 => 0,
        1 | 2 if fraction.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{fraction:0<2}").parse::<i64>().ok()?
        }
        // More precision than money has: a float artefact; round to cents.
        _ if fraction.bytes().all(|b| b.is_ascii_digit()) => {
            let rounded = format!("0.{fraction}").parse::<f64>().ok()? * 100.0;
            rounded.round() as i64
        }
        _ => return None,
    };
    let amount = whole
        .parse::<i64>()
        .ok()?
        .checked_mul(100)?
        .checked_add(fraction)?;
    Some(if negative { -amount } else { amount })
}

/// Hundredths as "1499.50".
pub fn money(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let cents = cents.unsigned_abs();
    format!("{sign}{}.{:02}", cents / 100, cents % 100)
}

/// An amount re-written as "1499.50", or `None`.
pub fn amount(value: &Value) -> Option<String> {
    cents(value).map(money)
}

/// The sum of the amounts that are present; `None` if none is.
pub fn sum(amounts: impl IntoIterator<Item = Option<i64>>) -> Option<String> {
    let present: Vec<i64> = amounts.into_iter().flatten().collect();
    (!present.is_empty()).then(|| money(present.iter().sum()))
}

/// Indian Standard Time, for marketplaces that send times without an offset.
fn ist() -> FixedOffset {
    FixedOffset::east_opt(5 * 3600 + 30 * 60).expect("valid offset")
}

/// A time as UTC ISO 8601. Text without an offset is read as Indian time
/// (Flipkart documents that). Text that is not a time is passed on as it is.
pub fn utc(value: &Value) -> Option<String> {
    let text = text(value)?;
    if let Ok(time) = DateTime::parse_from_rfc3339(&text) {
        return Some(format_utc(time.with_timezone(&Utc)));
    }
    // An offset written without a colon, as some APIs send: +0530.
    for format in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f%z"] {
        if let Ok(time) = DateTime::parse_from_str(&text, format) {
            return Some(format_utc(time.with_timezone(&Utc)));
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(local) = NaiveDateTime::parse_from_str(&text, format)
            && let Some(time) = ist().from_local_datetime(&local).single()
        {
            return Some(format_utc(time.with_timezone(&Utc)));
        }
    }
    Some(text)
}

fn format_utc(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn amounts_are_exact() {
        assert_eq!(cents(&json!("1499.5")), Some(149950));
        assert_eq!(cents(&json!("559.0")), Some(55900));
        assert_eq!(cents(&json!(349.9)), Some(34990));
        assert_eq!(cents(&json!(349.90000000000003)), Some(34990));
        assert_eq!(cents(&json!(12)), Some(1200));
        assert_eq!(cents(&json!("-5.25")), Some(-525));
        assert_eq!(cents(&json!("abc")), None);
        assert_eq!(cents(&json!(null)), None);
        assert_eq!(money(55900), "559.00");
        assert_eq!(money(-525), "-5.25");
        assert_eq!(sum([Some(100), None, Some(250)]), Some("3.50".to_string()));
        assert_eq!(sum([None, None]), None);
    }

    #[test]
    fn times_become_utc() {
        assert_eq!(
            super::utc(&serde_json::json!("2026-11-20T06:15:00Z")).unwrap(),
            "2026-11-20T06:15:00Z"
        );
        assert_eq!(
            super::utc(&serde_json::json!("2026-11-20T11:45:00+05:30")).unwrap(),
            "2026-11-20T06:15:00Z"
        );
        // No offset: Indian time.
        assert_eq!(
            super::utc(&serde_json::json!("2026-11-20T11:45:00")).unwrap(),
            "2026-11-20T06:15:00Z"
        );
        assert_eq!(
            super::utc(&serde_json::json!("2026-11-20 11:45:00.000")).unwrap(),
            "2026-11-20T06:15:00Z"
        );
        assert_eq!(
            super::utc(&serde_json::json!("someday")).unwrap(),
            "someday"
        );
        assert_eq!(super::utc(&serde_json::json!("")), None);
    }

    #[test]
    fn locations_are_deduplicated() {
        let place = |id: Option<&str>, city: &str| Location {
            location_id: id.map(str::to_string),
            city: Some(city.to_string()),
            ..Location::default()
        };
        let list = distinct_locations([
            place(Some("L1"), "Tirupur"),
            // Same ID, fewer details: the same place.
            Location {
                location_id: Some("L1".to_string()),
                ..Location::default()
            },
            place(None, "Reading"),
            place(None, "Reading"),
            place(Some("L2"), "Tirupur"),
        ]);
        assert_eq!(
            list,
            [
                place(Some("L1"), "Tirupur"),
                place(None, "Reading"),
                place(Some("L2"), "Tirupur")
            ]
        );
        assert_eq!(Location::default().known(), None);
    }
}

/// Whether a payment method or gateway name means cash on delivery: "COD",
/// "Cash on Delivery (COD)", "CashOnDelivery" (Amazon), "Shiprocket COD",
/// "GoKwik COD", "Pay on Delivery"...
pub fn is_cash_on_delivery(name: &str) -> bool {
    let lower = name.to_lowercase();
    let squashed: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word == "cod")
        || squashed.contains("cashondelivery")
        || squashed.contains("payondelivery")
        || squashed.contains("cashondeliv")
}

#[cfg(test)]
mod cod_tests {
    use super::is_cash_on_delivery;

    #[test]
    fn cash_on_delivery_in_its_many_names() {
        for cod in [
            "COD",
            "Cash on Delivery (COD)",
            "CashOnDelivery",
            "Shiprocket COD",
            "GoKwik COD",
            "Pay on Delivery",
            "cash_on_delivery",
        ] {
            assert!(is_cash_on_delivery(cod), "{cod}");
        }
        for prepaid in ["Razorpay", "Standard", "PayU", "Cashfree", "codeless pay"] {
            assert!(!is_cash_on_delivery(prepaid), "{prepaid}");
        }
    }

    #[test]
    fn offsets_without_a_colon_are_read() {
        assert_eq!(
            super::utc(&serde_json::json!("2026-11-20T10:00:00+0530")).as_deref(),
            super::utc(&serde_json::json!("2026-11-20T10:00:00+05:30")).as_deref()
        );
        assert!(super::utc(&serde_json::json!("2026-11-20T10:00:00.250+0530")).is_some());
    }
}

#[cfg(test)]
mod shipment_state_tests {
    use super::{ShipmentState::*, Status};

    use super::ShipmentState;

    fn overall(states: &[ShipmentState], order: Status) -> ShipmentState {
        ShipmentState::overall(states, order)
    }

    #[test]
    fn the_shipment_furthest_behind_sets_the_order() {
        assert_eq!(
            overall(&[Delivered, InTransit], Status::Fulfilled),
            InTransit
        );
        assert_eq!(
            overall(&[Delivered, Delivered], Status::Fulfilled),
            Delivered
        );
        assert_eq!(
            overall(&[OutForDelivery], Status::Fulfilled),
            OutForDelivery
        );
    }

    #[test]
    fn what_needs_attention_wins() {
        assert_eq!(
            overall(&[Delivered, DeliveryFailed], Status::Fulfilled),
            DeliveryFailed
        );
        assert_eq!(
            overall(&[Delivered, ReturnRequested], Status::Fulfilled),
            ReturnRequested
        );
        assert_eq!(
            overall(&[Returning, ReturnRequested], Status::Fulfilled),
            Returning
        );
        assert_eq!(overall(&[Lost, Returning], Status::Fulfilled), Lost);
        assert_eq!(overall(&[Delivered, Returned], Status::Fulfilled), Returned);
    }

    #[test]
    fn cancelled_shipments_count_only_when_nothing_else_is_left() {
        assert_eq!(
            overall(&[Cancelled, Delivered], Status::Fulfilled),
            Delivered
        );
        assert_eq!(overall(&[Cancelled], Status::Cancelled), Cancelled);
        assert_eq!(overall(&[Cancelled], Status::Open), Cancelled);
    }

    #[test]
    fn unshipped_items_keep_the_order_not_shipped() {
        assert_eq!(overall(&[], Status::Open), NotShipped);
        assert_eq!(overall(&[], Status::Pending), NotShipped);
        assert_eq!(
            overall(&[Delivered], Status::PartiallyFulfilled),
            NotShipped
        );
        assert_eq!(overall(&[], Status::Cancelled), Cancelled);
        assert_eq!(overall(&[], Status::Returned), Returned);
        // Shipped, but the marketplace sent no parcels: not guessed.
        assert_eq!(overall(&[], Status::Fulfilled), Unknown);
        assert_eq!(overall(&[Unknown], Status::Fulfilled), Unknown);
    }

    #[test]
    fn states_are_snake_case_words() {
        assert_eq!(
            serde_json::to_value(OutForDelivery).unwrap(),
            "out_for_delivery"
        );
        assert_eq!(serde_json::to_value(NotShipped).unwrap(), "not_shipped");
    }
}
