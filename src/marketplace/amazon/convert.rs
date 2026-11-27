//! Amazon order (Orders API 2026-01-01 `Order`) -> the common OMS order format.
//!
//! Buyer, recipient (delivery address) and packages are asked for. If Amazon
//! refuses buyer or recipient to the app, `customer` or `ship_to` is empty.

use serde_json::Value;

use super::NAME;
use crate::marketplace::order::{
    CommonOrder, CommonOrderItem, Fulfillment, Location, Place, Shipment, Status, amount, cents,
    distinct_locations, lower, money, sum, text, utc,
};

pub fn to_common(order: &Value) -> CommonOrder {
    let fulfillment = &order["fulfillment"];
    let marketplace_status = text(&fulfillment["fulfillmentStatus"]);
    let lines = order["orderItems"].as_array().cloned().unwrap_or_default();
    let address = &order["recipient"]["deliveryAddress"];

    // Line amounts by kind, from each line's proceeds breakdown.
    let by_kind = |wanted: fn(&str) -> bool| {
        sum(lines.iter().flat_map(|line| {
            line["proceeds"]["breakdowns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"].as_str().is_some_and(wanted))
                .map(|part| cents(&part["subtotal"]["amount"]))
                .collect::<Vec<_>>()
        }))
    };

    let shipments: Vec<Shipment> = order["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|package| Shipment {
            shipment_id: text(&package["packageReferenceId"]),
            carrier: text(&package["carrier"]),
            tracking_number: text(&package["trackingNumber"]),
            status: text(&package["packageStatus"]["detailedStatus"])
                .or_else(|| text(&package["packageStatus"]["status"])),
            shipped_at: utc(&package["shipTime"]),
            ship_from: ship_from(&package["shipFromAddress"]),
        })
        .collect();

    CommonOrder {
        marketplace: NAME,
        order_id: text(&order["orderId"]).unwrap_or_default(),
        marketplace_order_id: None,
        status: status(marketplace_status.as_deref()),
        payment_status: None,
        payment_method: None,
        fulfillment_status: marketplace_status.as_deref().map(str::to_lowercase),
        marketplace_status,
        ordered_at: utc(&order["createdTime"]),
        updated_at: utc(&order["lastUpdatedTime"]),
        cancelled_at: None,
        customer: text(&address["name"]).or_else(|| text(&order["buyer"]["buyerName"])),
        account_name: text(&order["buyer"]["buyerName"]),
        ship_to: place(address),
        // Amazon names the address each package left from; an order that
        // has not shipped has none yet.
        ship_from: distinct_locations(shipments.iter().filter_map(|s| s.ship_from.clone())),
        currency: text(&order["proceeds"]["grandTotal"]["currencyCode"]).or_else(|| {
            lines
                .iter()
                .find_map(|line| text(&line["proceeds"]["proceedsTotal"]["currencyCode"]))
        }),
        subtotal: by_kind(|kind| kind == "ITEM"),
        discount: by_kind(|kind| kind.contains("DISCOUNT") || kind.contains("PROMOTION")),
        shipping: by_kind(|kind| kind == "SHIPPING"),
        tax: by_kind(|kind| kind.contains("TAX")),
        total: amount(&order["proceeds"]["grandTotal"]["amount"]),
        items: lines.iter().map(item).collect(),
        items_complete: true,
        fulfillment: Fulfillment {
            channel: text(&order["salesChannel"]["marketplaceName"])
                .or_else(|| text(&order["salesChannel"]["channelName"])),
            fulfilled_by: lower(&fulfillment["fulfilledBy"]),
            service_level: lower(&fulfillment["fulfillmentServiceLevel"]),
            dispatch_after: utc(&fulfillment["shipByWindow"]["earliestDateTime"]),
            ship_by: utc(&fulfillment["shipByWindow"]["latestDateTime"]),
            deliver_by: utc(&fulfillment["deliverByWindow"]["latestDateTime"]),
        },
        shipments,
        programs: order["programs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(text)
            .collect(),
        raw: order.clone(),
    }
}

/// Amazon's fulfillment status in the common words. Unknown values count as
/// open, and the original stays in `marketplace_status`.
fn status(fulfillment_status: Option<&str>) -> Status {
    let status = fulfillment_status.unwrap_or_default().to_uppercase();
    if status.contains("CANCEL") {
        Status::Cancelled
    } else if status.contains("PARTIAL") {
        Status::PartiallyFulfilled
    } else if status == "SHIPPED" || status == "DELIVERED" {
        Status::Fulfilled
    } else if status.starts_with("PENDING") || status.contains("UNCONFIRMED") {
        Status::Pending
    } else {
        Status::Open
    }
}

fn item(line: &Value) -> CommonOrderItem {
    let ordered = line["quantityOrdered"].as_i64().unwrap_or(0);
    CommonOrderItem {
        item_id: text(&line["orderItemId"]),
        sku: text(&line["product"]["sellerSku"]),
        title: text(&line["product"]["title"]),
        quantity: ordered,
        ordered_quantity: ordered,
        unit_price: amount(&line["product"]["price"]["unitPrice"]["amount"]),
        line_total: amount(&line["proceeds"]["proceedsTotal"]["amount"]).or_else(|| {
            cents(&line["product"]["price"]["unitPrice"]["amount"])
                .and_then(|unit| unit.checked_mul(ordered))
                .map(money)
        }),
        status: None,
    }
}

fn place(address: &Value) -> Option<Place> {
    let place = Place {
        city: text(&address["city"]),
        state: text(&address["stateOrRegion"]),
        postal_code: text(&address["postalCode"]),
        country: text(&address["countryCode"]),
    };
    (place != Place::default()).then_some(place)
}

/// The seller's address a package left from, without street lines.
fn ship_from(address: &Value) -> Option<Location> {
    Location {
        location_id: None,
        name: text(&address["name"]),
        city: text(&address["city"]),
        state: text(&address["stateOrRegion"]),
        postal_code: text(&address["postalCode"]),
        country: text(&address["countryCode"]),
    }
    .known()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two orders exactly as Amazon's sandbox returned them.
    fn orders() -> Vec<Value> {
        serde_json::from_str(include_str!("sandbox_orders.json")).unwrap()
    }

    #[test]
    fn converts_a_shipped_order() {
        let order = to_common(&orders()[0]);
        assert_eq!(order.marketplace, "amazon");
        assert_eq!(order.order_id, "202-7654321-1098765");
        assert_eq!(order.status, Status::Fulfilled);
        assert_eq!(order.marketplace_status.as_deref(), Some("SHIPPED"));
        assert_eq!(order.ordered_at.as_deref(), Some("2024-12-24T14:20:00Z"));
        assert_eq!(order.customer.as_deref(), Some("Sarah Thompson"));
        assert_eq!(order.account_name.as_deref(), Some("Sarah Thompson"));
        assert_eq!(order.currency.as_deref(), Some("GBP"));
        assert_eq!(order.total.as_deref(), Some("34.99"));
        assert_eq!(order.subtotal.as_deref(), Some("34.99"));
        assert_eq!(order.items.len(), 1);
        let line = &order.items[0];
        assert_eq!(line.sku.as_deref(), Some("ECHO-DOT-4-UK-CHARCOAL-SINGLE"));
        assert_eq!(line.quantity, 1);
        assert_eq!(line.unit_price.as_deref(), Some("34.99"));
        assert_eq!(line.line_total.as_deref(), Some("34.99"));
        assert_eq!(order.fulfillment.channel.as_deref(), Some("Amazon.co.uk"));
        assert_eq!(order.fulfillment.fulfilled_by.as_deref(), Some("merchant"));
        assert_eq!(
            order.fulfillment.ship_by.as_deref(),
            Some("2024-12-25T23:59:59Z")
        );
        assert_eq!(order.shipments.len(), 1);
        assert_eq!(order.shipments[0].carrier.as_deref(), Some("DPD"));
        assert_eq!(
            order.shipments[0].status.as_deref(),
            Some("OUT_FOR_DELIVERY")
        );
        assert_eq!(order.programs, ["PRIME"]);
        let from = Location {
            location_id: None,
            name: Some("SmartHome Electronics Warehouse".to_string()),
            city: Some("Reading".to_string()),
            state: Some("England".to_string()),
            postal_code: Some("RG6 1AZ".to_string()),
            country: Some("GB".to_string()),
        };
        assert_eq!(order.shipments[0].ship_from.as_ref(), Some(&from));
        assert_eq!(order.ship_from, [from]);
        let to = order.ship_to.unwrap();
        assert_eq!(to.city.as_deref(), Some("London"));
        assert_eq!(to.country.as_deref(), Some("GB"));
    }

    #[test]
    fn converts_an_unshipped_order() {
        let order = to_common(&orders()[1]);
        assert_eq!(order.status, Status::Open);
        assert_eq!(order.total.as_deref(), Some("299.90"));
        assert_eq!(order.currency.as_deref(), Some("BRL"));
        assert!(order.shipments.is_empty());
        assert!(order.ship_from.is_empty());
    }

    #[test]
    fn statuses() {
        assert_eq!(status(Some("PENDING")), Status::Pending);
        assert_eq!(status(Some("UNSHIPPED")), Status::Open);
        assert_eq!(
            status(Some("PARTIALLY_SHIPPED")),
            Status::PartiallyFulfilled
        );
        assert_eq!(status(Some("SHIPPED")), Status::Fulfilled);
        assert_eq!(status(Some("CANCELLED")), Status::Cancelled);
        assert_eq!(status(Some("CANCELED")), Status::Cancelled);
        assert_eq!(status(None), Status::Open);
    }

    #[test]
    fn a_live_order_without_buyer_data_still_converts() {
        let mut order = orders()[1].clone();
        order.as_object_mut().unwrap().remove("buyer");
        order.as_object_mut().unwrap().remove("recipient");
        let order = to_common(&order);
        assert_eq!(order.customer, None);
        assert_eq!(order.account_name, None);
        assert_eq!(order.ship_to, None);
    }
}
