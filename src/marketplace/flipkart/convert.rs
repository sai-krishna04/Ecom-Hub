//! Flipkart shipments (Seller API v3) -> orders in the common OMS format.
//!
//! Flipkart works on shipments: each shipment holds order items, and each
//! order item names its order. A date-range search returns shipments, so
//! they are grouped back into orders here; one order can span shipments.
//!
//! Addresses, the buyer's name and courier tracking come from Flipkart's
//! shipment details, attached to each shipment as `details` (see the module
//! above); without them those fields are empty.
//!
//! Prices (`priceComponents`) are in rupees. `totalPrice` is what the buyer
//! pays for the line (customerPrice + shippingCharge). Flipkart does not
//! document whether the components are per unit, so no unit price is given.

use serde_json::{Value, json};

use super::NAME;
use crate::marketplace::order::{
    CommonOrder, CommonOrderItem, Fulfillment, Location, Place, Shipment, Status, amount, cents,
    distinct_locations, lower, sum, text, utc,
};

/// Group shipments into orders, in the order the orders first appear.
pub fn to_common(shipments: &[Value]) -> Vec<CommonOrder> {
    let mut orders: Vec<(String, Vec<Value>)> = Vec::new();
    for shipment in shipments {
        let order_ids = shipment_order_ids(shipment);
        // A shipment without order items is kept under its own ID.
        let ids = if order_ids.is_empty() {
            vec![text(&shipment["shipmentId"]).unwrap_or_default()]
        } else {
            order_ids
        };
        for id in ids {
            match orders.iter_mut().find(|(known, _)| *known == id) {
                Some((_, list)) => list.push(shipment.clone()),
                None => orders.push((id, vec![shipment.clone()])),
            }
        }
    }
    orders
        .into_iter()
        .map(|(id, shipments)| order(&id, &shipments))
        .collect()
}

fn shipment_order_ids(shipment: &Value) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for line in shipment["orderItems"].as_array().into_iter().flatten() {
        if let Some(id) = text(&line["orderId"])
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

fn order(order_id: &str, shipments: &[Value]) -> CommonOrder {
    // Only this order's lines (a shipment could in principle mix orders).
    let lines: Vec<&Value> = shipments
        .iter()
        .flat_map(|shipment| shipment["orderItems"].as_array().into_iter().flatten())
        .filter(|line| text(&line["orderId"]).is_none_or(|id| id == order_id))
        .collect();
    let statuses = distinct(lines.iter().filter_map(|line| text(&line["status"])));
    let status = order_status(&statuses);
    let price = |field: &str| {
        sum(lines
            .iter()
            .map(|line| cents(&line["priceComponents"][field])))
    };

    CommonOrder {
        marketplace: NAME,
        order_id: order_id.to_string(),
        marketplace_order_id: None,
        status,
        marketplace_status: (!statuses.is_empty()).then(|| statuses.join(", ")),
        payment_status: None,
        payment_method: lines.iter().find_map(|line| lower(&line["paymentType"])),
        fulfillment_status: None,
        ordered_at: earliest(lines.iter().map(|line| utc(&line["orderDate"]))),
        updated_at: latest(shipments.iter().map(|shipment| utc(&shipment["updatedAt"]))),
        cancelled_at: if status == Status::Cancelled {
            latest(lines.iter().map(|line| utc(&line["cancellationDate"])))
        } else {
            None
        },
        customer: shipments
            .iter()
            .find_map(|s| person(detail(s, "deliveryAddress")))
            .or_else(|| {
                shipments
                    .iter()
                    .find_map(|s| person(detail(s, "buyerDetails")))
            }),
        account_name: shipments
            .iter()
            .find_map(|s| person(detail(s, "buyerDetails"))),
        ship_to: shipments.iter().find_map(ship_to),
        // Flipkart gives each shipment the ID of the seller's warehouse.
        ship_from: distinct_locations(shipments.iter().filter_map(location)),
        currency: Some("INR".to_string()),
        subtotal: price("customerPrice"),
        discount: None,
        shipping: price("shippingCharge"),
        tax: None,
        total: price("totalPrice"),
        items: lines.iter().map(|line| item(line)).collect(),
        items_complete: true,
        fulfillment: Fulfillment {
            channel: Some("Flipkart".to_string()),
            fulfilled_by: None,
            service_level: None,
            dispatch_after: earliest(shipments.iter().map(|s| utc(&s["dispatchAfterDate"]))),
            // The earliest deadline is the one that matters.
            ship_by: earliest(shipments.iter().map(|s| utc(&s["dispatchByDate"]))),
            deliver_by: None,
        },
        shipments: shipments
            .iter()
            .map(|shipment| Shipment {
                shipment_id: text(&shipment["shipmentId"]),
                carrier: courier(shipment, "vendorName"),
                tracking_number: courier(shipment, "trackingId"),
                status: {
                    let statuses = distinct(
                        shipment["orderItems"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|line| text(&line["status"])),
                    );
                    (!statuses.is_empty()).then(|| statuses.join(", "))
                },
                shipped_at: None,
                ship_from: location(shipment),
            })
            .collect(),
        programs: Vec::new(),
        raw: json!({ "orderId": order_id, "shipments": shipments }),
    }
}

/// The details of a shipment, with a fallback to the shipment itself in
/// case Flipkart sends the fields there.
fn detail<'a>(shipment: &'a Value, field: &str) -> &'a Value {
    match &shipment["details"][field] {
        Value::Null => &shipment[field],
        found => found,
    }
}

/// Flipkart names the state in `state`, and also documents `stateName`.
fn state(address: &Value) -> Option<String> {
    text(&address["state"]).or_else(|| text(&address["stateName"]))
}

fn ship_to(shipment: &Value) -> Option<Place> {
    let address = detail(shipment, "deliveryAddress");
    let place = Place {
        city: text(&address["city"]),
        state: state(address),
        postal_code: text(&address["pincode"]),
        country: None,
    };
    // Flipkart only delivers in India.
    (place != Place::default()).then(|| Place {
        country: Some("IN".to_string()),
        ..place
    })
}

/// "First Last" from Flipkart's `firstName` and `lastName`.
fn person(person: &Value) -> Option<String> {
    let full = [text(&person["firstName"]), text(&person["lastName"])]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    (!full.is_empty()).then_some(full)
}

/// The seller's warehouse a shipment leaves from: its ID, and the seller
/// address from the details where present.
fn location(shipment: &Value) -> Option<Location> {
    let address = detail(shipment, "sellerAddress");
    let has_address = address.is_object();
    Location {
        location_id: text(&shipment["locationId"])
            .or_else(|| text(&shipment["details"]["locationId"])),
        name: None,
        city: text(&address["city"]),
        state: state(address),
        postal_code: text(&address["pincode"]),
        country: has_address.then(|| "IN".to_string()),
    }
    .known()
}

/// The delivery courier's name or tracking ID, from the first sub-shipment.
fn courier(shipment: &Value, field: &str) -> Option<String> {
    detail(shipment, "subShipments")
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|sub| text(&sub["courierDetails"]["deliveryDetails"][field]))
}

fn item(line: &Value) -> CommonOrderItem {
    let quantity = line["quantity"].as_i64().unwrap_or(0);
    let cancelled = text(&line["status"]).as_deref() == Some("CANCELLED");
    CommonOrderItem {
        item_id: text(&line["orderItemId"]),
        sku: text(&line["sku"]),
        // Not in Flipkart's documented fields, but read when sent.
        title: text(&line["title"]),
        quantity: if cancelled { 0 } else { quantity },
        ordered_quantity: quantity,
        unit_price: None,
        line_total: amount(&line["priceComponents"]["totalPrice"]),
        status: text(&line["status"]),
    }
}

/// The order's status from its lines' statuses. Cancelled lines are ignored
/// while other lines are still on the order.
fn order_status(statuses: &[String]) -> Status {
    let live: Vec<&str> = statuses
        .iter()
        .map(String::as_str)
        .filter(|status| *status != "CANCELLED")
        .collect();
    if live.is_empty() {
        return if statuses.is_empty() {
            Status::Open
        } else {
            Status::Cancelled
        };
    }
    let shipped = |status: &&str| {
        matches!(
            *status,
            "SHIPPED" | "DELIVERED" | "PICKUP_COMPLETE" | "RETURN_REQUESTED" | "RETURNED"
        )
    };
    if live.iter().all(|status| *status == "RETURNED") {
        Status::Returned
    } else if live.iter().all(shipped) {
        Status::Fulfilled
    } else if live.iter().any(shipped) {
        Status::PartiallyFulfilled
    } else {
        Status::Open
    }
}

fn distinct(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        if !out.contains(&value) {
            out.push(value);
        }
    }
    out
}

// UTC ISO 8601 text sorts in time order.
fn earliest(times: impl Iterator<Item = Option<String>>) -> Option<String> {
    times.flatten().min()
}
fn latest(times: impl Iterator<Item = Option<String>>) -> Option<String> {
    times.flatten().max()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built from the fields Flipkart documents for the shipment search
    /// (no real Flipkart response is available yet).
    fn shipment(id: &str, order_id: &str, status: &str, total: f64) -> Value {
        json!({
            "shipmentId": id,
            "dispatchAfterDate": "2026-11-21T10:00:00+05:30",
            "dispatchByDate": "2026-11-22T18:00:00+05:30",
            "updatedAt": "2026-11-21T12:30:00+05:30",
            "hold": false,
            "locationId": "LOC123",
            "orderItems": [{
                "orderItemId": format!("{id}-1"),
                "orderId": order_id,
                "orderDate": "2026-11-20T15:45:00+05:30",
                "status": status,
                "quantity": 1,
                "sku": "ESD-TSHIRT-BLK-M",
                "title": "Classic T-Shirt",
                "paymentType": "COD",
                "priceComponents": {
                    "sellingPrice": total - 40.0,
                    "customerPrice": total - 40.0,
                    "shippingCharge": 40.0,
                    "totalPrice": total,
                    "flipkartDiscount": 0.0
                }
            }]
        })
    }

    #[test]
    fn shipments_are_grouped_into_orders() {
        let orders = to_common(&[
            shipment("S1", "OD1", "SHIPPED", 539.9),
            shipment("S2", "OD2", "READY_TO_DISPATCH", 449.0),
            shipment("S3", "OD1", "APPROVED", 349.0),
        ]);
        assert_eq!(orders.len(), 2);

        let first = &orders[0];
        assert_eq!(first.order_id, "OD1");
        assert_eq!(first.items.len(), 2);
        assert_eq!(first.shipments.len(), 2);
        assert_eq!(first.status, Status::PartiallyFulfilled);
        assert_eq!(
            first.marketplace_status.as_deref(),
            Some("SHIPPED, APPROVED")
        );
        assert_eq!(first.total.as_deref(), Some("888.90"));
        assert_eq!(first.shipping.as_deref(), Some("80.00"));
        assert_eq!(first.subtotal.as_deref(), Some("808.90"));
        assert_eq!(first.currency.as_deref(), Some("INR"));
        assert_eq!(first.payment_method.as_deref(), Some("cod"));
        // Indian time, written in UTC.
        assert_eq!(first.ordered_at.as_deref(), Some("2026-11-20T10:15:00Z"));
        assert_eq!(
            first.fulfillment.ship_by.as_deref(),
            Some("2026-11-22T12:30:00Z")
        );
        assert_eq!(first.raw["shipments"].as_array().unwrap().len(), 2);
        // Both shipments leave the same warehouse: one place.
        assert_eq!(first.ship_from.len(), 1);
        assert_eq!(first.ship_from[0].location_id.as_deref(), Some("LOC123"));
        assert_eq!(
            first.shipments[1]
                .ship_from
                .as_ref()
                .unwrap()
                .location_id
                .as_deref(),
            Some("LOC123")
        );

        assert_eq!(orders[1].status, Status::Open);
        // Without shipment details: no address, buyer or tracking.
        assert_eq!(first.ship_to, None);
        assert_eq!(first.customer, None);
        assert_eq!(first.account_name, None);
        assert_eq!(first.shipments[0].tracking_number, None);
    }

    #[test]
    fn details_give_addresses_buyer_and_tracking() {
        let mut with_details = shipment("S1", "OD1", "SHIPPED", 539.9);
        // Field names as Flipkart documents them for GET /v3/shipments/{ids}.
        with_details["details"] = json!({
            "shipmentId": "S1",
            "orderId": "OD1",
            "locationId": "LOC123",
            "deliveryAddress": {
                "firstName": "Priya", "lastName": "Raman",
                "addressLine1": "12 MG Road", "city": "Bengaluru",
                "state": "Karnataka", "stateCode": "KA", "pincode": "560001",
                "contactNumber": "9999999999"
            },
            "sellerAddress": {
                "sellerName": "ESSDEE", "addressLine1": "4/1, 3rd Street",
                "city": "Tirupur", "stateName": "Tamil Nadu", "pincode": "641604"
            },
            "buyerDetails": { "firstName": "Priya", "lastName": "Raman" },
            "subShipments": [{
                "subShipmentId": "S1-1",
                "courierDetails": {
                    "pickupDetails": { "vendorName": "Ekart", "trackingId": "P1" },
                    "deliveryDetails": { "vendorName": "Ekart", "trackingId": "FMPC123456" }
                }
            }]
        });
        let order = &to_common(&[with_details])[0];

        let to = order.ship_to.as_ref().unwrap();
        assert_eq!(to.city.as_deref(), Some("Bengaluru"));
        assert_eq!(to.state.as_deref(), Some("Karnataka"));
        assert_eq!(to.postal_code.as_deref(), Some("560001"));
        assert_eq!(to.country.as_deref(), Some("IN"));
        assert_eq!(order.customer.as_deref(), Some("Priya Raman"));
        assert_eq!(order.account_name.as_deref(), Some("Priya Raman"));

        let from = &order.ship_from[0];
        assert_eq!(from.location_id.as_deref(), Some("LOC123"));
        assert_eq!(from.city.as_deref(), Some("Tirupur"));
        assert_eq!(from.state.as_deref(), Some("Tamil Nadu"));
        assert_eq!(from.postal_code.as_deref(), Some("641604"));

        assert_eq!(order.shipments[0].carrier.as_deref(), Some("Ekart"));
        assert_eq!(
            order.shipments[0].tracking_number.as_deref(),
            Some("FMPC123456")
        );
    }

    #[test]
    fn order_statuses() {
        let statuses =
            |list: &[&str]| order_status(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(statuses(&["CANCELLED"]), Status::Cancelled);
        assert_eq!(statuses(&["CANCELLED", "DELIVERED"]), Status::Fulfilled);
        assert_eq!(statuses(&["RETURNED"]), Status::Returned);
        assert_eq!(statuses(&["PACKED"]), Status::Open);
        assert_eq!(
            statuses(&["DELIVERED", "PACKED"]),
            Status::PartiallyFulfilled
        );
        assert_eq!(statuses(&[]), Status::Open);
    }

    #[test]
    fn a_cancelled_line_has_no_units_left() {
        let order = &to_common(&[shipment("S1", "OD9", "CANCELLED", 100.0)])[0];
        assert_eq!(order.status, Status::Cancelled);
        assert_eq!(order.items[0].quantity, 0);
        assert_eq!(order.items[0].ordered_quantity, 1);
    }
}
