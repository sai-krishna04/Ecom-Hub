//! Flipkart shipments (Seller API v3) -> orders in the common OMS format.
//!
//! Flipkart works on shipments: each shipment holds order items, and each
//! order item names its order. A date-range search returns shipments, so
//! they are grouped back into orders here; one order can span shipments.
//!
//! Addresses, the buyer's name and courier tracking come from Flipkart's
//! shipment details, attached to each shipment as `details`, and invoice
//! number, date and GST rates from its invoices, attached as `invoice` (see
//! the module above); without them those fields are empty.
//!
//! Prices (`priceComponents`) are in rupees. `totalPrice` is what the buyer
//! pays for the line (customerPrice + shippingCharge). Flipkart does not
//! document whether the components are per unit, so no unit price is given.

use serde_json::{Value, json};

use super::NAME;
use crate::marketplace::order::{
    Address, Attribute, CommonOrder, CommonOrderItem, Fulfillment, Invoice, Location, Shipment,
    ShipmentItem, ShipmentState, Status, TaxLine, amount, cents, distinct_locations, lower, money,
    sum, text, utc,
};

/// Group shipments into orders, in the order the orders first appear.
pub fn to_common(shipments: &[Value]) -> Vec<CommonOrder> {
    let mut orders: Vec<(String, Vec<Value>)> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for shipment in shipments {
        // The same shipment twice (it changed state between two searches)
        // would count its lines twice: only its first copy is used here (the
        // fetch already keeps the newest one).
        if let Some(id) = shipment["shipmentId"].as_str().filter(|id| !id.is_empty()) {
            if seen.contains(&id) {
                continue;
            }
            seen.push(id);
        }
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
    let mut lines: Vec<&Value> = Vec::new();
    for line in shipments
        .iter()
        .flat_map(|shipment| shipment["orderItems"].as_array().into_iter().flatten())
        .filter(|line| text(&line["orderId"]).is_none_or(|id| id == order_id))
    {
        // An order item listed again (in another shipment copy) counts once.
        let id = text(&line["orderItemId"]);
        if id.is_some() && lines.iter().any(|known| text(&known["orderItemId"]) == id) {
            continue;
        }
        lines.push(line);
    }
    let statuses = distinct(lines.iter().filter_map(|line| line_status(line, shipments)));
    let status = order_status(&statuses);
    // Money counts the lines still part of the order: a cancelled line of a
    // partly cancelled order is not paid for. A wholly cancelled order keeps
    // the value it had.
    let live: Vec<&Value> = lines
        .iter()
        .copied()
        .filter(|line| text(&line["status"]).as_deref() != Some("CANCELLED"))
        .collect();
    let counted: &[&Value] = if live.is_empty() { &lines } else { &live };
    let price = |field: &str| {
        sum(counted
            .iter()
            .map(|line| cents(&line["priceComponents"][field])))
    };
    let shipping_address = shipments
        .iter()
        .find_map(|s| address(detail(s, "deliveryAddress")));
    let billing_address = shipments
        .iter()
        .find_map(|s| address(detail(s, "billingAddress")));
    let invoices: Vec<&Value> = shipments
        .iter()
        .map(|s| &s["invoice"])
        .filter(|i| i.is_object())
        .collect();
    let payment_methods = distinct(lines.iter().filter_map(|line| text(&line["paymentType"])));

    let mut common = CommonOrder {
        marketplace: NAME,
        order_id: order_id.to_string(),
        status,
        marketplace_status: (!statuses.is_empty()).then(|| statuses.join(", ")),
        payment_method: lines.iter().find_map(|line| lower(&line["paymentType"])),
        payment_methods,
        ordered_at: earliest(lines.iter().map(|line| utc(&line["orderDate"]))),
        updated_at: latest(shipments.iter().map(|shipment| utc(&shipment["updatedAt"]))),
        cancelled_at: if status == Status::Cancelled {
            latest(lines.iter().map(|line| utc(&line["cancellationDate"])))
        } else {
            None
        },
        cancel_reason: if status == Status::Cancelled {
            lines.iter().find_map(|line| cancel_reason(line))
        } else {
            None
        },
        customer: shipping_address
            .as_ref()
            .and_then(|a| a.name.clone())
            .or_else(|| {
                shipments
                    .iter()
                    .find_map(|s| person(detail(s, "buyerDetails")))
            }),
        account_name: shipments
            .iter()
            .find_map(|s| person(detail(s, "buyerDetails"))),
        // Flipkart shares the buyer's contact only for self-ship orders.
        phone: shipping_address.as_ref().and_then(|a| a.phone.clone()),
        ship_to: shipping_address.as_ref().and_then(Address::place),
        shipping_address,
        billing_address,
        // Flipkart gives each shipment the ID of the seller's warehouse.
        ship_from: distinct_locations(shipments.iter().filter_map(location)),
        currency: Some("INR".to_string()),
        subtotal: price("customerPrice"),
        discount: sum(counted.iter().map(|line| promotion(line))),
        shipping: price("shippingCharge"),
        total: price("totalPrice"),
        invoice: invoices.first().map(|invoice| invoice_of(invoice)),
        items: lines
            .iter()
            .map(|line| {
                let mut item = item(line, &invoices);
                item.status = line_status(line, shipments);
                item
            })
            .collect(),
        items_complete: true,
        fulfillment: Fulfillment {
            channel: Some("Flipkart".to_string()),
            dispatch_after: earliest(shipments.iter().map(|s| utc(&s["dispatchAfterDate"]))),
            // The earliest deadline is the one that matters.
            ship_by: earliest(shipments.iter().map(|s| utc(&s["dispatchByDate"]))),
            ..Fulfillment::default()
        },
        shipments: shipments
            .iter()
            .map(|shipment| Shipment {
                shipment_id: text(&shipment["shipmentId"]),
                carrier: courier(shipment, "vendorName"),
                tracking_number: courier(shipment, "trackingId"),
                // With what the returns API says on top (see `line_status`).
                status: {
                    let statuses = distinct(
                        own_lines(shipment, order_id)
                            .filter_map(|line| line_status(line, shipments)),
                    );
                    (!statuses.is_empty()).then(|| statuses.join(", "))
                },
                state: {
                    let states: Vec<ShipmentState> = own_lines(shipment, order_id)
                        .map(|line| line_state(line_status(line, shipments).as_deref()))
                        .collect();
                    let lines_status = order_status(&distinct(
                        own_lines(shipment, order_id)
                            .filter_map(|line| line_status(line, shipments)),
                    ));
                    ShipmentState::overall(&states, lines_status)
                },
                // Only this order's items: a shipment shared with another
                // order does not list that order's items here.
                items: own_lines(shipment, order_id)
                    .map(|line| ShipmentItem {
                        item_id: text(&line["orderItemId"]),
                        quantity: line["quantity"].as_i64(),
                    })
                    .collect(),
                invoice: Some(&shipment["invoice"])
                    .filter(|invoice| invoice.is_object())
                    .map(invoice_of),
                ship_from: location(shipment),
                ..Shipment::default()
            })
            .collect(),
        attributes: shipments
            .iter()
            .filter(|s| s["hold"].as_bool() == Some(true))
            .map(|s| Attribute {
                name: "ON_HOLD".to_string(),
                value: text(&s["shipmentId"]),
            })
            .collect(),
        raw: json!({ "orderId": order_id, "shipments": shipments }),
        ..CommonOrder::default()
    };
    let states: Vec<ShipmentState> = common.shipments.iter().map(|s| s.state).collect();
    common.shipment_status = ShipmentState::overall(&states, status);
    common
}

/// Where a Flipkart order item is (its status, see `line_status`), in the
/// common words.
fn line_state(status: Option<&str>) -> ShipmentState {
    use ShipmentState::*;
    match status.unwrap_or_default().to_uppercase().as_str() {
        "APPROVED" | "ON_HOLD" => NotShipped,
        "PACKING_IN_PROGRESS" | "PACKED" | "FORM_FAILED" | "READY_TO_DISPATCH" => ReadyToShip,
        "PICKUP_COMPLETE" | "SHIPPED" => InTransit,
        "DELIVERED" => Delivered,
        "RETURN_REQUESTED" => ReturnRequested,
        "RETURNED" => Returned,
        "CANCELLED" => Cancelled,
        _ => Unknown,
    }
}

/// The lines of a shipment that belong to this order.
fn own_lines<'a>(shipment: &'a Value, order_id: &'a str) -> impl Iterator<Item = &'a Value> {
    shipment["orderItems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |line| text(&line["orderId"]).is_none_or(|id| id == order_id))
}

fn invoice_of(invoice: &Value) -> Invoice {
    Invoice {
        number: text(&invoice["InvoiceNumber"]).or_else(|| text(&invoice["invoiceNumber"])),
        date: utc(&invoice["invoiceDate"]),
    }
}

/// A line's status, with what the returns API says on top: a completed
/// return makes a delivered line RETURNED, one still open RETURN_REQUESTED.
/// (The shipment searches do not show returns.) A cancelled return, or a
/// cancelled line, changes nothing.
fn line_status(line: &Value, shipments: &[Value]) -> Option<String> {
    let status = text(&line["status"]);
    if status.as_deref() == Some("CANCELLED") {
        return status;
    }
    let id = text(&line["orderItemId"]);
    let returns: Vec<String> = shipments
        .iter()
        .flat_map(|shipment| shipment["returns"].as_array().into_iter().flatten())
        .filter(|ret| id.is_some() && text(&ret["orderItemId"]) == id)
        .filter_map(|ret| text(&ret["status"]).map(|s| s.to_uppercase()))
        .filter(|s| !s.contains("CANCEL"))
        .collect();
    if returns.iter().any(|s| s.contains("COMPLETE")) {
        Some("RETURNED".to_string())
    } else if !returns.is_empty() {
        Some("RETURN_REQUESTED".to_string())
    } else {
        status
    }
}

/// The seller's promotion on a line: customerPrice is documented as
/// sellingPrice minus the promotion discount. `None` if there is none.
fn promotion(line: &Value) -> Option<i64> {
    let prices = &line["priceComponents"];
    let off = cents(&prices["sellingPrice"])? - cents(&prices["customerPrice"])?;
    (off > 0).then_some(off)
}

fn cancel_reason(line: &Value) -> Option<String> {
    match (
        text(&line["cancellationReason"]),
        text(&line["cancellationSubReason"]),
    ) {
        (Some(reason), Some(sub)) => Some(format!("{reason}: {sub}")),
        (reason, sub) => reason.or(sub),
    }
}

fn address(address: &Value) -> Option<Address> {
    let found = Address {
        name: person(address),
        line1: text(&address["addressLine1"]),
        line2: text(&address["addressLine2"]),
        landmark: text(&address["landmark"]),
        city: text(&address["city"]),
        state: state(address),
        state_code: text(&address["stateCode"]),
        postal_code: text(&address["pincode"]),
        phone: text(&address["contactNumber"]),
        ..Address::default()
    }
    .known()?;
    // Flipkart only delivers in India.
    Some(Address {
        country: Some("IN".to_string()),
        ..found
    })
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

fn item(line: &Value, invoices: &[&Value]) -> CommonOrderItem {
    let quantity = line["quantity"].as_i64().unwrap_or(0);
    let cancelled = text(&line["status"]).as_deref() == Some("CANCELLED");
    let id = text(&line["orderItemId"]);
    // This line on the shipment's invoice, if there is one.
    let invoiced = invoices
        .iter()
        .flat_map(|invoice| invoice["orderItems"].as_array().into_iter().flatten())
        .find(|entry| id.is_some() && text(&entry["orderItemId"]) == id);
    let tax_lines = invoiced
        .map(|entry| {
            let details = match &entry["TaxDetails"] {
                Value::Null => &entry["taxDetails"],
                found => found,
            };
            [
                ("CGST", "cgstRate"),
                ("SGST", "sgstRate"),
                ("IGST", "igstRate"),
            ]
            .into_iter()
            .filter_map(|(title, field)| {
                let rate = details[field].as_f64().filter(|rate| *rate > 0.0)?;
                Some(TaxLine {
                    title: Some(title.to_string()),
                    rate_percent: Some(rate),
                    amount: None,
                })
            })
            .collect()
        })
        .unwrap_or_default();
    let mut attributes = Vec::new();
    if line["isReplacement"].as_bool() == Some(true) {
        attributes.push(Attribute {
            name: "REPLACEMENT".to_string(),
            value: Some("true".to_string()),
        });
    }
    CommonOrderItem {
        item_id: id,
        sku: text(&line["sku"]),
        // Not in Flipkart's documented fields, but read when sent.
        title: text(&line["title"]),
        product_id: text(&line["fsn"]),
        listing_id: text(&line["listingId"]),
        hsn_code: text(&line["hsn"]),
        quantity: if cancelled { 0 } else { quantity },
        ordered_quantity: quantity,
        line_total: amount(&line["priceComponents"]["totalPrice"])
            .or_else(|| invoiced.and_then(|entry| amount(&entry["invoiceAmount"]))),
        discount: promotion(line).map(money),
        shipping: amount(&line["priceComponents"]["shippingCharge"]),
        tax_lines,
        status: text(&line["status"]),
        cancel_reason: cancel_reason(line),
        attributes,
        ..CommonOrderItem::default()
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

        let address = order.shipping_address.as_ref().unwrap();
        assert_eq!(address.name.as_deref(), Some("Priya Raman"));
        assert_eq!(address.line1.as_deref(), Some("12 MG Road"));
        assert_eq!(address.state_code.as_deref(), Some("KA"));
        assert_eq!(address.country.as_deref(), Some("IN"));
        assert_eq!(order.phone.as_deref(), Some("9999999999"));
        assert_eq!(order.items[0].shipping.as_deref(), Some("40.00"));
        assert_eq!(order.items[0].product_id, None);
        assert_eq!(order.shipments[0].carrier.as_deref(), Some("Ekart"));
        assert_eq!(
            order.shipments[0].tracking_number.as_deref(),
            Some("FMPC123456")
        );
    }

    #[test]
    fn invoices_promotions_and_cancellations() {
        let mut shipped = shipment("S1", "OD1", "SHIPPED", 539.9);
        shipped["orderItems"][0]["fsn"] = json!("TSHFSN123");
        shipped["orderItems"][0]["listingId"] = json!("LSTTSH123");
        // A seller promotion: customer price below selling price.
        shipped["orderItems"][0]["priceComponents"]["sellingPrice"] = json!(549.9);
        shipped["invoice"] = json!({
            "shipmentId": "S1",
            "invoiceDate": "2026-11-21T10:00:00+05:30",
            "InvoiceNumber": "FAAB12345",
            "orderItems": [{
                "orderItemId": "S1-1",
                "invoiceAmount": 539.9,
                "TaxDetails": { "cgstRate": 2.5, "sgstRate": 2.5, "igstRate": 0.0 }
            }]
        });
        let order = &to_common(&[shipped])[0];
        let invoice = order.invoice.as_ref().unwrap();
        assert_eq!(invoice.number.as_deref(), Some("FAAB12345"));
        assert_eq!(invoice.date.as_deref(), Some("2026-11-21T04:30:00Z"));
        let item = &order.items[0];
        assert_eq!(item.product_id.as_deref(), Some("TSHFSN123"));
        assert_eq!(item.listing_id.as_deref(), Some("LSTTSH123"));
        assert_eq!(item.tax_lines.len(), 2);
        assert_eq!(item.tax_lines[0].title.as_deref(), Some("CGST"));
        assert_eq!(item.tax_lines[0].rate_percent, Some(2.5));
        assert_eq!(item.discount.as_deref(), Some("50.00"));
        assert_eq!(order.discount.as_deref(), Some("50.00"));
        assert_eq!(order.payment_methods, ["COD"]);

        let mut cancelled = shipment("S2", "OD2", "CANCELLED", 100.0);
        cancelled["orderItems"][0]["cancellationReason"] = json!("seller_cancellation");
        cancelled["orderItems"][0]["cancellationSubReason"] = json!("not_enough_inventory");
        let order = &to_common(&[cancelled])[0];
        assert_eq!(
            order.cancel_reason.as_deref(),
            Some("seller_cancellation: not_enough_inventory")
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

    #[test]
    fn a_shipment_seen_twice_counts_once() {
        let first = shipment("S1", "OD7", "PACKED", 100.0);
        let later = shipment("S1", "OD7", "CANCELLED", 100.0);
        let orders = to_common(&[first, later]);
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].items.len(), 1);
        assert_eq!(orders[0].total.as_deref(), Some("100.00"));
    }

    #[test]
    fn cancelled_lines_are_not_in_the_total() {
        let mut both = shipment("S1", "OD8", "DELIVERED", 100.0);
        let mut cancelled = shipment("S2", "OD8", "CANCELLED", 40.0)["orderItems"][0].clone();
        cancelled["orderItemId"] = json!("OI-2");
        both["orderItems"].as_array_mut().unwrap().push(cancelled);
        let order = &to_common(&[both])[0];
        assert_eq!(order.status, Status::Fulfilled);
        assert_eq!(order.items.len(), 2);
        assert_eq!(order.total.as_deref(), Some("100.00"));
    }

    #[test]
    fn returns_mark_their_lines() {
        let mut delivered = shipment("S1", "OD1", "DELIVERED", 100.0);
        let line_id = delivered["orderItems"][0]["orderItemId"].clone();
        delivered["returns"] = json!([{ "orderItemId": line_id, "status": "COMPLETED" }]);
        let order = &to_common(&[delivered.clone()])[0];
        assert_eq!(order.status, Status::Returned);
        assert_eq!(order.items[0].status.as_deref(), Some("RETURNED"));
        assert_eq!(order.shipment_status, ShipmentState::Returned);

        delivered["returns"] = json!([{ "orderItemId": line_id, "status": "CREATED" }]);
        let order = &to_common(&[delivered.clone()])[0];
        assert_eq!(order.status, Status::Fulfilled);
        assert_eq!(order.items[0].status.as_deref(), Some("RETURN_REQUESTED"));

        assert_eq!(order.shipments[0].state, ShipmentState::ReturnRequested);
        assert_eq!(order.shipment_status, ShipmentState::ReturnRequested);

        // A cancelled return changes nothing.
        delivered["returns"] = json!([{ "orderItemId": line_id, "status": "CANCELLED" }]);
        assert_eq!(
            to_common(&[delivered])[0].items[0].status.as_deref(),
            Some("DELIVERED")
        );
    }

    #[test]
    fn a_shared_shipment_lists_only_the_orders_own_items_and_every_invoice() {
        let mut first = shipment("S1", "OD1", "DELIVERED", 100.0);
        let other = shipment("S1", "OD2", "DELIVERED", 50.0);
        let mut lines = first["orderItems"].as_array().unwrap().clone();
        lines.extend(other["orderItems"].as_array().unwrap().iter().cloned());
        first["orderItems"] = json!(lines);
        first["invoice"] = json!({ "invoiceNumber": "INV-1" });
        let mut second = shipment("S2", "OD1", "DELIVERED", 20.0);
        second["invoice"] = json!({ "invoiceNumber": "INV-2" });

        let orders = to_common(&[first, second]);
        let od1 = orders.iter().find(|o| o.order_id == "OD1").unwrap();
        assert_eq!(od1.shipments[0].items.len(), 1);
        let numbers: Vec<_> = od1
            .shipments
            .iter()
            .map(|s| s.invoice.as_ref().and_then(|i| i.number.clone()))
            .collect();
        assert_eq!(
            numbers,
            [Some("INV-1".to_string()), Some("INV-2".to_string())]
        );
    }

    #[test]
    fn line_states_in_common_words() {
        assert_eq!(line_state(Some("APPROVED")), ShipmentState::NotShipped);
        assert_eq!(
            line_state(Some("READY_TO_DISPATCH")),
            ShipmentState::ReadyToShip
        );
        assert_eq!(
            line_state(Some("PICKUP_COMPLETE")),
            ShipmentState::InTransit
        );
        assert_eq!(line_state(Some("SHIPPED")), ShipmentState::InTransit);
        assert_eq!(line_state(Some("DELIVERED")), ShipmentState::Delivered);
        assert_eq!(
            line_state(Some("RETURN_REQUESTED")),
            ShipmentState::ReturnRequested
        );
        assert_eq!(line_state(Some("RETURNED")), ShipmentState::Returned);
        assert_eq!(line_state(Some("CANCELLED")), ShipmentState::Cancelled);
        assert_eq!(line_state(Some("NEW_WORD")), ShipmentState::Unknown);
        assert_eq!(line_state(None), ShipmentState::Unknown);
    }
}
