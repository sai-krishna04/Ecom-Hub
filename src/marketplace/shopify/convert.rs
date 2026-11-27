//! Shopify order (GraphQL `Order` node, as asked for in `orders_query`)
//! -> the common OMS order format.

use serde_json::Value;

use super::NAME;
use crate::marketplace::order::{
    CommonOrder, CommonOrderItem, Fulfillment, Location, Place, Shipment, Status, amount, cents,
    distinct_locations, lower, money, text, utc,
};

pub fn to_common(order: &Value) -> CommonOrder {
    let fulfillment = text(&order["displayFulfillmentStatus"]);
    let cancelled = !order["cancelledAt"].is_null();
    let status = if cancelled {
        Status::Cancelled
    } else {
        match fulfillment.as_deref() {
            Some("FULFILLED") => Status::Fulfilled,
            Some("PARTIALLY_FULFILLED") => Status::PartiallyFulfilled,
            Some("RESTOCKED") => Status::Returned,
            _ => Status::Open,
        }
    };

    let items = order["lineItems"]["nodes"]
        .as_array()
        .map(|nodes| nodes.iter().map(item).collect())
        .unwrap_or_default();

    // Each fulfillment is a shipment. Fulfillments that failed or were
    // cancelled never left, so they are not counted.
    let shipments: Vec<Shipment> = order["fulfillments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| {
            !matches!(
                f["status"].as_str(),
                Some("CANCELLED" | "ERROR" | "FAILURE")
            )
        })
        .map(shipment)
        .collect();
    // Where the unshipped part is to leave from (only asked for when the
    // store granted fulfillment-order access), then where shipments left from.
    let assigned = order["fulfillmentOrders"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|fo| fo["status"].as_str() != Some("CANCELLED"))
        .filter_map(|fo| assigned_location(&fo["assignedLocation"]));
    let ship_from =
        distinct_locations(assigned.chain(shipments.iter().filter_map(|s| s.ship_from.clone())));

    CommonOrder {
        marketplace: NAME,
        // "#1001" -> "1001": the same value the fetch by order ID accepts.
        order_id: order["name"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches('#')
            .to_string(),
        marketplace_order_id: text(&order["id"]),
        status,
        marketplace_status: if cancelled {
            Some("CANCELLED".to_string())
        } else {
            fulfillment
        },
        payment_status: lower(&order["displayFinancialStatus"]),
        payment_method: None,
        fulfillment_status: lower(&order["displayFulfillmentStatus"]),
        ordered_at: utc(&order["createdAt"]),
        updated_at: utc(&order["updatedAt"]),
        cancelled_at: utc(&order["cancelledAt"]),
        // Only when the app is approved for names (see `OrdersQuery`).
        customer: text(&order["shippingAddress"]["name"])
            .or_else(|| text(&order["billingAddress"]["name"])),
        // Only with the read_customers scope; a guest checkout has none.
        account_name: text(&order["customer"]["displayName"]),
        // Only when the app is approved for addresses (see `OrdersQuery`).
        ship_to: ship_to(&order["shippingAddress"]),
        ship_from,
        currency: text(&order["currencyCode"]),
        subtotal: shop_amount(&order["subtotalPriceSet"]),
        discount: shop_amount(&order["totalDiscountsSet"]),
        shipping: shop_amount(&order["totalShippingPriceSet"]),
        tax: shop_amount(&order["totalTaxSet"]),
        total: shop_amount(&order["totalPriceSet"]),
        items,
        items_complete: order["lineItems"]["pageInfo"]["hasNextPage"].as_bool() != Some(true),
        fulfillment: Fulfillment::default(),
        shipments,
        programs: Vec::new(),
        raw: order.clone(),
    }
}

fn item(line: &Value) -> CommonOrderItem {
    let quantity = line["currentQuantity"]
        .as_i64()
        .or_else(|| line["quantity"].as_i64())
        .unwrap_or(0);
    let unit = cents(&line["originalUnitPriceSet"]["shopMoney"]["amount"]);
    CommonOrderItem {
        item_id: text(&line["id"]),
        // Shopify sends "" or null for a product without a SKU.
        sku: text(&line["sku"]),
        title: text(&line["name"]),
        quantity,
        ordered_quantity: line["quantity"].as_i64().unwrap_or(0),
        unit_price: unit.map(money),
        // Before order-level discounts; those are in the order's `discount`.
        line_total: unit.and_then(|unit| unit.checked_mul(quantity)).map(money),
        status: None,
    }
}

fn ship_to(address: &Value) -> Option<Place> {
    let place = Place {
        city: text(&address["city"]),
        state: text(&address["province"]),
        postal_code: text(&address["zip"]),
        country: text(&address["countryCodeV2"]),
    };
    (place != Place::default()).then_some(place)
}

fn shipment(fulfillment: &Value) -> Shipment {
    let tracking = &fulfillment["trackingInfo"][0];
    let location = &fulfillment["location"];
    let address = &location["address"];
    Shipment {
        shipment_id: text(&fulfillment["id"]),
        carrier: text(&tracking["company"]),
        tracking_number: text(&tracking["number"]),
        status: text(&fulfillment["status"]),
        shipped_at: utc(&fulfillment["createdAt"]),
        ship_from: Location {
            location_id: text(&location["id"]),
            name: text(&location["name"]),
            city: text(&address["city"]),
            state: text(&address["province"]),
            postal_code: text(&address["zip"]),
            country: text(&address["countryCode"]),
        }
        .known(),
    }
}

/// A fulfillment order's `FulfillmentOrderAssignedLocation`.
fn assigned_location(assigned: &Value) -> Option<Location> {
    Location {
        location_id: text(&assigned["location"]["id"]),
        name: text(&assigned["name"]),
        city: text(&assigned["city"]),
        state: text(&assigned["province"]),
        postal_code: text(&assigned["zip"]),
        country: text(&assigned["countryCode"]),
    }
    .known()
}

/// The amount of a `MoneyBag`, in the shop's own currency.
fn shop_amount(money: &Value) -> Option<String> {
    amount(&money["shopMoney"]["amount"])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marketplace::shopify::mock;

    #[test]
    fn converts_a_fulfilled_order() {
        let orders = mock::orders();
        let order = to_common(&orders[0]);

        assert_eq!(order.marketplace, "shopify");
        assert_eq!(order.order_id, "1001");
        assert_eq!(
            order.marketplace_order_id.as_deref(),
            Some("gid://shopify/Order/5550001001")
        );
        assert_eq!(order.status, Status::Fulfilled);
        assert_eq!(order.marketplace_status.as_deref(), Some("FULFILLED"));
        assert_eq!(order.payment_status.as_deref(), Some("paid"));
        assert_eq!(order.ordered_at.as_deref(), Some("2026-11-20T06:15:00Z"));
        assert_eq!(order.currency.as_deref(), Some("INR"));
        assert_eq!(order.total.as_deref(), Some("1548.00"));
        assert_eq!(order.items.len(), 1);
        assert_eq!(order.items[0].sku.as_deref(), Some("ESD-TSHIRT-BLK-M"));
        assert_eq!(order.items[0].quantity, 2);
        assert_eq!(order.items[0].ordered_quantity, 2);
        assert_eq!(order.items[0].unit_price.as_deref(), Some("699.00"));
        assert_eq!(order.items[0].line_total.as_deref(), Some("1398.00"));
        assert!(order.items_complete);
        assert_eq!(order.raw, orders[0]);

        // Shipped from the store's warehouse, with tracking.
        assert_eq!(order.shipments.len(), 1);
        let shipment = &order.shipments[0];
        assert_eq!(shipment.carrier.as_deref(), Some("Delhivery"));
        assert_eq!(shipment.tracking_number.as_deref(), Some("DL123456789IN"));
        assert_eq!(shipment.status.as_deref(), Some("SUCCESS"));
        assert_eq!(shipment.shipped_at.as_deref(), Some("2026-11-21T05:00:00Z"));
        let warehouse = Location {
            location_id: Some("gid://shopify/Location/7770001".to_string()),
            name: Some("Tirupur Warehouse".to_string()),
            city: Some("Tirupur".to_string()),
            state: Some("Tamil Nadu".to_string()),
            postal_code: Some("641604".to_string()),
            country: Some("IN".to_string()),
        };
        assert_eq!(shipment.ship_from.as_ref(), Some(&warehouse));
        assert_eq!(order.ship_from, [warehouse]);

        let to = order.ship_to.unwrap();
        assert_eq!(to.city.as_deref(), Some("Bengaluru"));
        assert_eq!(to.state.as_deref(), Some("Karnataka"));
        assert_eq!(to.postal_code.as_deref(), Some("560001"));
        assert_eq!(to.country.as_deref(), Some("IN"));
        assert_eq!(order.customer.as_deref(), Some("Asha Kumar"));
        // A gift: placed from another account.
        assert_eq!(order.account_name.as_deref(), Some("Meera Kumar"));
    }

    #[test]
    fn maps_every_status() {
        let orders = mock::orders();
        let statuses: Vec<Status> = orders.iter().map(|o| to_common(o).status).collect();
        assert_eq!(
            statuses,
            [Status::Fulfilled, Status::Open, Status::Cancelled]
        );
        assert_eq!(
            to_common(&orders[2]).marketplace_status.as_deref(),
            Some("CANCELLED")
        );
    }

    #[test]
    fn a_missing_sku_and_truncated_items_are_reported() {
        let orders = mock::orders();
        let open = to_common(&orders[1]);
        assert_eq!(open.items.len(), 2);
        assert_eq!(open.items[1].sku, None);
        // The gift wrap was removed by an order edit.
        assert_eq!(open.items[1].quantity, 0);
        assert_eq!(open.items[1].ordered_quantity, 1);
        assert_eq!(open.items[1].line_total.as_deref(), Some("0.00"));

        let mut order = orders[0].clone();
        order["lineItems"]["pageInfo"]["hasNextPage"] = true.into();
        assert!(!to_common(&order).items_complete);
    }

    #[test]
    fn unshipped_orders_ship_from_the_assigned_location() {
        let mut order = mock::orders()[1].clone();
        assert!(to_common(&order).ship_from.is_empty());
        // No shipping address (the app not approved for it, or none given).
        assert_eq!(to_common(&order).ship_to, None);
        assert_eq!(to_common(&order).customer, None);
        assert_eq!(to_common(&order).account_name, None);

        // No shipping address (a pickup order): the billing name is used.
        order["billingAddress"] = serde_json::json!({ "name": "Ravi Shankar" });
        assert_eq!(to_common(&order).customer.as_deref(), Some("Ravi Shankar"));

        order["fulfillmentOrders"] = serde_json::json!({ "nodes": [
            { "status": "OPEN", "assignedLocation": {
                "name": "Tirupur Warehouse", "city": "Tirupur", "province": "Tamil Nadu",
                "zip": "641604", "countryCode": "IN",
                "location": { "id": "gid://shopify/Location/7770001" } } },
            { "status": "CANCELLED", "assignedLocation": {
                "name": "Old Store", "location": { "id": "gid://shopify/Location/1" } } }
        ]});
        let order = to_common(&order);
        assert_eq!(order.ship_from.len(), 1);
        assert_eq!(
            order.ship_from[0].name.as_deref(),
            Some("Tirupur Warehouse")
        );
        assert!(order.shipments.is_empty());
    }

    #[test]
    fn serializes_with_the_common_field_names() {
        let json = serde_json::to_value(to_common(&mock::orders()[2])).unwrap();
        assert_eq!(json["order_id"], "1003");
        assert_eq!(json["status"], "cancelled");
        assert_eq!(json["cancelled_at"], "2026-11-22T10:00:00Z");
        assert_eq!(json["items"][0]["quantity"], 1);
        assert_eq!(json["raw"]["name"], "#1003");
    }
}
