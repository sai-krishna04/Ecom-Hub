//! The short order format the OMS app asks for by default: only what it
//! shows, the same for every marketplace. A field the marketplace did not
//! send is `null`.
//!
//! ```text
//! marketplace, seller_id, order_id, ordered_at, status
//! customer_name, phone, address { line1, line2, line3, landmark, city,
//!                                 district, state, postal_code, country }
//! currency, total_amount, total_tax
//! items:        [ { serial_no, item_id, sku, name, uom, quantity,
//!                   unit_price, tax, image_url,
//!                   shipments: [ { state, quantity } ] } ]
//! transactions: [ { transaction_id, type, amount, method, status, date } ]
//! shipment_status
//! shipments:    [ { shipment_id, state, status, carrier, tracking_number,
//!                   tracking_url, shipped_at, delivered_at } ]
//! ```
//!
//! It is built from the full common format (`order`), which stays available
//! with `view=full`.

use serde_json::{Map, Value, json};

use crate::error::ApiError;

/// Which format an answer's orders are in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum View {
    /// The short format (the default).
    Summary,
    /// The full common format, raw marketplace order included.
    Full,
}

impl View {
    /// `view=summary` (or no `view`) or `view=full`.
    pub fn parse(value: Option<&str>) -> Result<Self, ApiError> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("summary") => Ok(Self::Summary),
            Some("full") => Ok(Self::Full),
            Some(_) => Err(ApiError::BadRequest(
                "view must be summary or full".to_string(),
            )),
        }
    }

    /// One order (full common format) in this view.
    pub fn order(self, order: Value) -> Value {
        match self {
            Self::Summary => summary(&order),
            Self::Full => order,
        }
    }
}

/// The short form of one order in the full common format.
pub fn summary(order: &Value) -> Value {
    let shipping = &order["shipping_address"];
    json!({
        "marketplace": order["marketplace"],
        "seller_id": order["seller_id"],
        "order_id": order["order_id"],
        "ordered_at": order["ordered_at"],
        "status": order["status"],
        "customer_name": first(&[&order["customer"], &shipping["name"]]),
        "phone": first(&[&order["phone"], &shipping["phone"]]),
        "address": address(order),
        "currency": order["currency"],
        "total_amount": order["total"],
        "total_tax": total_tax(order),
        "items": items(order),
        // false: the order has more lines than were fetched (Shopify).
        "items_complete": order["items_complete"].as_bool().unwrap_or(true),
        "transactions": transactions(order),
        // Where the parcels are, in common words (see `ShipmentState`).
        "shipment_status": order["shipment_status"],
        "shipments": shipments(order),
    })
}

/// Each parcel: where it is (`state`, common words; `status`, the
/// marketplace's own) and how to track it.
fn shipments(order: &Value) -> Vec<Value> {
    list(&order["shipments"])
        .map(|shipment| {
            json!({
                "shipment_id": shipment["shipment_id"],
                "state": shipment["state"],
                "status": shipment["status"],
                "carrier": shipment["carrier"],
                "tracking_number": shipment["tracking_number"],
                "tracking_url": shipment["tracking_url"],
                "shipped_at": shipment["shipped_at"],
                "delivered_at": shipment["delivered_at"],
            })
        })
        .collect()
}

/// The first value that is not null.
fn first(values: &[&Value]) -> Value {
    values
        .iter()
        .find(|value| !value.is_null())
        .map_or(Value::Null, |value| (*value).clone())
}

const ADDRESS_FIELDS: [&str; 9] = [
    "line1",
    "line2",
    "line3",
    "landmark",
    "city",
    "district",
    "state",
    "postal_code",
    "country",
];

/// The full shipping address, or, when the marketplace sent only part of it,
/// the ship-to place (city, state, PIN code, country). Null if neither.
fn address(order: &Value) -> Value {
    let full = &order["shipping_address"];
    let source = if full.is_object() {
        full
    } else {
        &order["ship_to"]
    };
    if !source.is_object() {
        return Value::Null;
    }
    let map: Map<String, Value> = ADDRESS_FIELDS
        .iter()
        .map(|field| (field.to_string(), source[*field].clone()))
        .collect();
    Value::Object(map)
}

/// The order's tax, or the items' taxes added up if only those were sent.
fn total_tax(order: &Value) -> Value {
    if !order["tax"].is_null() {
        return order["tax"].clone();
    }
    // Added up in paise (whole numbers), never as floating point.
    let taxes: Vec<i64> = list(&order["items"])
        .filter_map(|item| paise(&item["tax"]))
        .collect();
    if taxes.is_empty() {
        Value::Null
    } else {
        taxes
            .iter()
            .try_fold(0i64, |sum, tax| sum.checked_add(*tax))
            .map_or(Value::Null, |total| Value::String(rupees(total)))
    }
}

/// "12.50" -> 1250. None for anything that is not a plain amount (NaN,
/// "inf", text).
fn paise(value: &Value) -> Option<i64> {
    let amount = number(value)?;
    (amount.is_finite() && amount.abs() < 1e15).then(|| (amount * 100.0).round() as i64)
}

fn rupees(paise: i64) -> String {
    let sign = if paise < 0 { "-" } else { "" };
    format!("{sign}{}.{:02}", paise.abs() / 100, paise.abs() % 100)
}

/// The item's unit price, else its line total divided by its quantity.
fn unit_price(item: &Value) -> Value {
    if !item["unit_price"].is_null() {
        return item["unit_price"].clone();
    }
    let quantity = item["quantity"].as_i64().filter(|q| *q > 0);
    match (paise(&item["line_total"]), quantity) {
        (Some(total), Some(quantity)) => Value::String(rupees((total + quantity / 2) / quantity)),
        _ => Value::Null,
    }
}

fn items(order: &Value) -> Vec<Value> {
    list(&order["items"])
        .enumerate()
        .map(|(index, item)| {
            json!({
                "serial_no": index + 1,
                "item_id": item["item_id"],
                "sku": item["sku"],
                "name": item["title"],
                // No marketplace sends a unit of measure.
                "uom": Value::Null,
                "quantity": item["quantity"],
                // Flipkart sends only the line's total: the unit price is
                // worked out from it when the marketplace gave none.
                "unit_price": unit_price(item),
                "line_total": item["line_total"],
                "tax": item["tax"],
                "image_url": item["image_url"],
                "shipments": item_shipments(order, &item["item_id"]),
            })
        })
        .collect()
}

/// Where this item's units are: the state of each shipment it is in and
/// how many of its units that shipment holds (`quantity` null if the
/// marketplace did not say). Empty when it is in no shipment yet.
fn item_shipments(order: &Value, item_id: &Value) -> Vec<Value> {
    if item_id.is_null() {
        return Vec::new();
    }
    list(&order["shipments"])
        .filter_map(|shipment| {
            list(&shipment["items"])
                .find(|line| &line["item_id"] == item_id)
                .map(|line| json!({ "state": shipment["state"], "quantity": line["quantity"] }))
        })
        .collect()
}

/// The marketplace's own payment transactions (Shopify), or else what the
/// order says about its payment and refunds (Amazon, Flipkart).
fn transactions(order: &Value) -> Vec<Value> {
    let own: Vec<Value> = list(&order["transactions"])
        .map(|transaction| {
            json!({
                "transaction_id": transaction["transaction_id"],
                "type": transaction["kind"],
                "amount": transaction["amount"],
                "method": transaction["method"],
                "status": transaction["status"],
                "date": transaction["at"],
            })
        })
        .collect();
    if !own.is_empty() {
        return own;
    }

    // Without the marketplace's own transactions, the payment is described
    // from the order, and only as far as the order shows it:
    // - prepaid: paid when ordered (also when later cancelled: the money was
    //   taken, and its refund is listed below);
    // - cash on delivery: pending until delivered; no payment at all for an
    //   order cancelled, or sent back without a refund (no cash collected);
    // - payment method unknown: listed unless the order was cancelled.
    let mut rows = Vec::new();
    let method = first(&[&order["payment_method"], &order["payment_methods"][0]]);
    let method_text = method.as_str().map(str::to_lowercase);
    let cod = method_text
        .as_deref()
        .is_some_and(|m| m.contains("cash") || super::order::is_cash_on_delivery(m));
    let state = order["status"].as_str().unwrap_or_default();
    let refunded = list(&order["refunds"]).next().is_some();
    let status = if !order["payment_status"].is_null() {
        order["payment_status"].clone()
    } else if cod {
        Value::from(match state {
            "fulfilled" | "returned" => "collected_on_delivery",
            _ => "pending",
        })
    } else if method_text.is_some() {
        Value::from("paid")
    } else {
        Value::Null
    };
    let never_paid = match (cod, method_text.is_some()) {
        (true, _) => matches!(state, "cancelled" | "pending") || (state == "returned" && !refunded),
        (false, true) => false,
        (false, false) => state == "cancelled",
    };
    if !order["total"].is_null() && !never_paid {
        rows.push(json!({
            "transaction_id": Value::Null,
            "type": "payment",
            "amount": order["total"],
            "method": method,
            "status": status,
            "date": order["ordered_at"],
        }));
    }
    for refund in list(&order["refunds"]) {
        rows.push(json!({
            "transaction_id": refund["refund_id"],
            "type": "refund",
            "amount": refund["amount"],
            "method": Value::Null,
            "status": Value::Null,
            "date": refund["refunded_at"],
        }));
    }
    rows
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::String(text) => text.trim().parse().ok(),
        other => other.as_f64(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_order_becomes_the_short_form() {
        let order = json!({
            "marketplace": "shopify", "order_id": "#1001", "ordered_at": "2026-11-20T05:00:00Z",
            "status": "fulfilled", "customer": "Asha Kumar", "phone": null, "currency": "INR",
            "total": "1050.00", "tax": null,
            "shipping_address": { "name": "Asha Kumar", "line1": "12 MG Road", "city": "Chennai",
                                  "state": "Tamil Nadu", "postal_code": "600001", "country": "IN",
                                  "phone": "+91 98400 00000", "kind": "residential" },
            "items": [
                { "item_id": "gid://shopify/LineItem/1", "sku": "TSHIRT-M", "title": "T-shirt",
                  "quantity": 2, "unit_price": "500.00", "tax": "47.62",
                  "image_url": "https://cdn.example/t.png" },
                { "item_id": "2", "sku": null, "title": "Gift wrap", "quantity": 1,
                  "unit_price": "50.00", "tax": "2.38", "image_url": null }
            ],
            "transactions": [
                { "transaction_id": "gid://shopify/OrderTransaction/9", "kind": "sale",
                  "status": "success", "amount": "1050.00", "method": "razorpay",
                  "at": "2026-11-20T05:00:01Z" }
            ]
        });
        let short = summary(&order);
        assert_eq!(short["customer_name"], "Asha Kumar");
        // Only on the address: taken from there.
        assert_eq!(short["phone"], "+91 98400 00000");
        assert_eq!(short["address"]["line1"], "12 MG Road");
        assert_eq!(short["address"]["line2"], Value::Null);
        assert!(short["address"].get("kind").is_none());
        assert_eq!(short["total_amount"], "1050.00");
        // No order tax: the items' taxes added up.
        assert_eq!(short["total_tax"], "50.00");
        assert_eq!(short["items"][0]["serial_no"], 1);
        assert_eq!(short["items"][1]["serial_no"], 2);
        assert_eq!(short["items"][0]["name"], "T-shirt");
        assert_eq!(short["items"][0]["uom"], Value::Null);
        assert_eq!(short["items"][1]["sku"], Value::Null);
        assert_eq!(short["items_complete"], true);
        assert_eq!(short["transactions"][0]["type"], "sale");
        assert_eq!(short["transactions"][0]["method"], "razorpay");
        assert!(short.get("raw").is_none());
        assert_eq!(short["shipments"], json!([]));
    }

    #[test]
    fn each_item_says_where_its_units_are() {
        let order = json!({
            "items": [
                { "item_id": "A", "quantity": 2 },
                { "item_id": "B", "quantity": 1 },
                { "item_id": "C", "quantity": 1 },
            ],
            "shipments": [
                { "state": "delivered", "items": [{ "item_id": "A", "quantity": 1 }, { "item_id": "B", "quantity": 1 }] },
                { "state": "returned", "items": [{ "item_id": "A", "quantity": 1 }] },
            ],
        });
        let short = summary(&order);
        assert_eq!(
            short["items"][0]["shipments"],
            json!([{ "state": "delivered", "quantity": 1 }, { "state": "returned", "quantity": 1 }])
        );
        assert_eq!(short["items"][1]["shipments"], json!([{ "state": "delivered", "quantity": 1 }]));
        assert_eq!(short["items"][2]["shipments"], json!([]));
    }

    #[test]
    fn shipments_keep_their_state_and_tracking() {
        let order = json!({
            "shipment_status": "in_transit",
            "shipments": [{ "shipment_id": "S1", "state": "in_transit", "status": "PICKED_UP",
                            "carrier": "ATS", "tracking_number": "3759", "items": [] }]
        });
        let short = summary(&order);
        assert_eq!(short["shipment_status"], "in_transit");
        assert_eq!(short["shipments"][0]["state"], "in_transit");
        assert_eq!(short["shipments"][0]["status"], "PICKED_UP");
        assert_eq!(short["shipments"][0]["tracking_number"], "3759");
        assert!(short["shipments"][0].get("items").is_none());
    }

    #[test]
    fn payment_and_refunds_stand_in_for_transactions() {
        let order = json!({
            "order_id": "408-1", "status": "returned", "total": "569.00", "tax": "61.00",
            "payment_method": "cod", "payment_status": null, "ordered_at": "2026-11-25T18:43:40Z",
            "ship_to": { "city": "CHANDIGARH", "state": "CHANDIGARH", "postal_code": "160036",
                         "country": "IN" },
            "refunds": [{ "refund_id": "r1", "amount": "569.00", "refunded_at": "2026-11-30T10:00:00Z" }]
        });
        let short = summary(&order);
        // Only the ship-to place was sent.
        assert_eq!(short["address"]["city"], "CHANDIGARH");
        assert_eq!(short["address"]["line1"], Value::Null);
        assert_eq!(short["total_tax"], "61.00");
        assert_eq!(short["transactions"][0]["type"], "payment");
        assert_eq!(short["transactions"][0]["method"], "cod");
        assert_eq!(short["transactions"][1]["type"], "refund");
        assert_eq!(short["transactions"][1]["amount"], "569.00");
        assert_eq!(short["customer_name"], Value::Null);

        // A cancelled order of unknown payment: nothing is made up.
        let cancelled = json!({ "status": "cancelled", "total": "100.00" });
        assert_eq!(summary(&cancelled)["transactions"], json!([]));
        assert_eq!(summary(&cancelled)["address"], Value::Null);

        // Cash on delivery not yet delivered: pending, not paid.
        let cod = json!({ "status": "open", "total": "100.00", "payment_method": "cod" });
        assert_eq!(summary(&cod)["transactions"][0]["status"], "pending");
        // ...cancelled or returned without a refund: no payment at all.
        for state in ["cancelled", "returned"] {
            let gone = json!({ "status": state, "total": "100.00", "payment_method": "cod" });
            assert_eq!(summary(&gone)["transactions"], json!([]));
        }
        // A prepaid order later cancelled was paid (and refunded).
        let prepaid = json!({ "status": "cancelled", "total": "100.00", "payment_method": "prepaid",
                              "refunds": [{ "refund_id": "r", "amount": "100.00" }] });
        let rows = &summary(&prepaid)["transactions"];
        assert_eq!(rows[0]["type"], "payment");
        assert_eq!(rows[0]["status"], "paid");
        assert_eq!(rows[1]["type"], "refund");

        // Flipkart: a unit price from the line total; tax added in paise.
        let flipkart = json!({ "status": "fulfilled", "items": [
            { "quantity": 3, "line_total": "100.00", "tax": "0.10" },
            { "quantity": 1, "line_total": "50.00", "tax": "0.20" }
        ]});
        let short = summary(&flipkart);
        assert_eq!(short["items"][0]["unit_price"], "33.33");
        assert_eq!(short["items"][0]["line_total"], "100.00");
        assert_eq!(short["total_tax"], "0.30");
    }
}
