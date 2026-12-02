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
//!                   unit_price, tax, image_url } ]
//! transactions: [ { transaction_id, type, amount, method, status, date } ]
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
        "transactions": transactions(order),
    })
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
    let taxes: Vec<f64> = list(&order["items"])
        .filter_map(|item| number(&item["tax"]))
        .collect();
    if taxes.is_empty() {
        Value::Null
    } else {
        Value::String(format!("{:.2}", taxes.iter().sum::<f64>()))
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
                "unit_price": item["unit_price"],
                "tax": item["tax"],
                "image_url": item["image_url"],
            })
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

    let mut rows = Vec::new();
    let cancelled = order["status"] == "cancelled";
    if !order["total"].is_null() && !cancelled {
        let method = first(&[&order["payment_method"], &order["payment_methods"][0]]);
        rows.push(json!({
            "transaction_id": Value::Null,
            "type": "payment",
            "amount": order["total"],
            "method": method,
            "status": order["payment_status"],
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
        assert_eq!(short["transactions"][0]["type"], "sale");
        assert_eq!(short["transactions"][0]["method"], "razorpay");
        assert!(short.get("raw").is_none());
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

        // A cancelled order was never paid.
        let cancelled = json!({ "status": "cancelled", "total": "100.00" });
        assert_eq!(summary(&cancelled)["transactions"], json!([]));
        assert_eq!(summary(&cancelled)["address"], Value::Null);
    }
}
