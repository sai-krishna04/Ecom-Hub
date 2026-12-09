//! Shopify order (GraphQL `Order` node, as asked for in `orders_query`)
//! -> the common OMS order format.

use serde_json::Value;

use super::NAME;
use crate::marketplace::order::{
    Address, CommonOrder, CommonOrderItem, Discount, Fulfillment, Location, Refund, Shipment,
    ShipmentItem, ShipmentState, ShippingLine, Status, TaxLine, Transaction, amount, attributes,
    cents, distinct_locations, is_cash_on_delivery, lower, money, text, texts, utc,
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
    // Every item came back (Shopify's return flow), whatever the fulfillment says.
    let status = if !cancelled && text(&order["returnStatus"]).as_deref() == Some("RETURNED") {
        Status::Returned
    } else {
        status
    };

    // Each fulfillment is a shipment. Fulfillments that failed or were
    // cancelled never left, so they are not counted.
    let shipments: Vec<Shipment> = list(&order["fulfillments"])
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
    let assigned = list(&order["fulfillmentOrders"]["nodes"])
        .filter(|fo| fo["status"].as_str() != Some("CANCELLED"))
        .filter_map(|fo| assigned_location(&fo["assignedLocation"]));
    let ship_from =
        distinct_locations(assigned.chain(shipments.iter().filter_map(|s| s.ship_from.clone())));

    // Only when the app is approved for protected customer data (see
    // `OrdersQuery`); a lower approval gives the town-level part only.
    let shipping_address = address(&order["shippingAddress"]);
    let billing_address = address(&order["billingAddress"]);
    let payment_methods = texts(&order["paymentGatewayNames"]);
    let tags = texts(&order["tags"]);

    // Returns are kept on the order, not on its fulfillments: an open
    // return outranks where the parcels are.
    let states: Vec<ShipmentState> = shipments.iter().map(|s| s.state).collect();
    let shipment_status = match text(&order["returnStatus"]).as_deref() {
        _ if cancelled => ShipmentState::Cancelled,
        Some("RETURN_REQUESTED") => ShipmentState::ReturnRequested,
        Some("IN_PROGRESS") => ShipmentState::Returning,
        Some("INSPECTION_COMPLETE" | "RETURNED") => ShipmentState::Returned,
        _ => ShipmentState::overall(&states, status),
    };

    CommonOrder {
        marketplace: NAME,
        seller_id: None,
        shipment_status,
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
        payment_method: payment_method(&payment_methods),
        fulfillment_status: lower(&order["displayFulfillmentStatus"]),
        ordered_at: utc(&order["processedAt"]).or_else(|| utc(&order["createdAt"])),
        updated_at: utc(&order["updatedAt"]),
        cancelled_at: utc(&order["cancelledAt"]),
        closed_at: utc(&order["closedAt"]),
        cancel_reason: lower(&order["cancelReason"]),
        customer: shipping_address
            .as_ref()
            .and_then(|a| a.name.clone())
            .or_else(|| billing_address.as_ref().and_then(|a| a.name.clone())),
        // Only with the read_customers scope; a guest checkout has none.
        account_name: text(&order["customer"]["displayName"]),
        email: text(&order["email"]).or_else(|| text(&order["customer"]["email"])),
        phone: text(&order["phone"])
            .or_else(|| shipping_address.as_ref().and_then(|a| a.phone.clone()))
            .or_else(|| text(&order["customer"]["phone"])),
        buyer_tax_id: None,
        ship_to: shipping_address.as_ref().and_then(Address::place),
        shipping_address,
        billing_address,
        ship_from,
        currency: text(&order["currencyCode"]),
        // The current amounts: after order edits, removed items and returns,
        // matching the items' current quantities. (The amounts at checkout
        // are kept only when a store's answer has no current ones.)
        subtotal: current(order, "currentSubtotalPriceSet", "subtotalPriceSet"),
        discount: current(order, "currentTotalDiscountsSet", "totalDiscountsSet"),
        shipping: current(order, "currentShippingPriceSet", "totalShippingPriceSet"),
        tax: current(order, "currentTotalTaxSet", "totalTaxSet"),
        total: current(order, "currentTotalPriceSet", "totalPriceSet"),
        refunded: shop_amount(&order["totalRefundedSet"]),
        taxes_included: order["taxesIncluded"].as_bool(),
        payment_methods,
        discounts: discounts(order),
        tax_lines: list(&order["taxLines"]).map(tax_line).collect(),
        shipping_lines: list(&order["shippingLines"]["nodes"])
            .map(|line| ShippingLine {
                title: text(&line["title"]),
                code: text(&line["code"]),
                carrier: text(&line["carrierIdentifier"]),
                price: shop_amount(&line["originalPriceSet"]),
                discounted_price: shop_amount(&line["discountedPriceSet"]),
            })
            .collect(),
        refunds: list(&order["refunds"])
            .map(|refund| Refund {
                refund_id: text(&refund["id"]),
                refunded_at: utc(&refund["createdAt"]),
                amount: shop_amount(&refund["totalRefundedSet"]),
                note: text(&refund["note"]),
            })
            .collect(),
        transactions: list(&order["transactions"])
            .map(|transaction| Transaction {
                transaction_id: text(&transaction["id"]),
                kind: lower(&transaction["kind"]),
                status: lower(&transaction["status"]),
                amount: shop_amount(&transaction["amountSet"]),
                method: text(&transaction["gateway"]),
                at: utc(&transaction["processedAt"]),
            })
            .collect(),
        invoice: None,
        items: list(&order["lineItems"]["nodes"]).map(item).collect(),
        items_complete: order["lineItems"]["pageInfo"]["hasNextPage"].as_bool() != Some(true),
        fulfillment: Fulfillment {
            // "Online Store", "Point of Sale", ...
            channel: text(&order["app"]["name"]).or_else(|| text(&order["sourceName"])),
            ..Fulfillment::default()
        },
        shipments,
        programs: Vec::new(),
        tags,
        note: text(&order["note"]),
        attributes: attributes(&order["customAttributes"], "key", "value"),
        test: order["test"].as_bool() == Some(true),
        raw: order.clone(),
    }
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// "cod" if the order is paid on delivery, "prepaid" if paid through a
/// gateway; `None` if Shopify names no gateway.
fn payment_method(gateways: &[String]) -> Option<String> {
    if gateways.is_empty() {
        return None;
    }
    let cod = gateways.iter().any(|gateway| is_cash_on_delivery(gateway));
    Some(if cod { "cod" } else { "prepaid" }.to_string())
}

fn address(address: &Value) -> Option<Address> {
    Address {
        name: text(&address["name"]),
        company: text(&address["company"]),
        line1: text(&address["address1"]),
        line2: text(&address["address2"]),
        city: text(&address["city"]),
        state: text(&address["province"]),
        state_code: text(&address["provinceCode"]),
        postal_code: text(&address["zip"]),
        country: text(&address["countryCodeV2"]),
        phone: text(&address["phone"]),
        ..Address::default()
    }
    .known()
}

fn discounts(order: &Value) -> Vec<Discount> {
    let mut found: Vec<Discount> = list(&order["discountApplications"]["nodes"])
        .map(|application| {
            let kind = match application["__typename"].as_str() {
                Some("DiscountCodeApplication") => Some("code"),
                Some("AutomaticDiscountApplication") => Some("automatic"),
                Some("ManualDiscountApplication") => Some("manual"),
                Some("ScriptDiscountApplication") => Some("script"),
                _ => None,
            };
            let value = &application["value"];
            Discount {
                code: text(&application["code"]),
                title: text(&application["title"]),
                kind: kind.map(str::to_string),
                amount: amount(&value["amount"]),
                percentage: value["percentage"].as_f64(),
            }
        })
        .collect();
    // Codes Shopify lists without an application (older orders).
    for code in texts(&order["discountCodes"]) {
        if !found
            .iter()
            .any(|d| d.code.as_deref() == Some(code.as_str()))
        {
            found.push(Discount {
                code: Some(code),
                kind: Some("code".to_string()),
                ..Discount::default()
            });
        }
    }
    found
}

fn tax_line(line: &Value) -> TaxLine {
    TaxLine {
        title: text(&line["title"]),
        // Shopify gives the rate as a fraction: 0.05 for 5%.
        rate_percent: line["rate"]
            .as_f64()
            .map(|rate| (rate * 10_000.0).round() / 100.0),
        amount: shop_amount(&line["priceSet"]),
    }
}

fn current(order: &Value, now: &str, at_checkout: &str) -> Option<String> {
    shop_amount(&order[now]).or_else(|| shop_amount(&order[at_checkout]))
}

fn item(line: &Value) -> CommonOrderItem {
    let quantity = line["currentQuantity"]
        .as_i64()
        .or_else(|| line["quantity"].as_i64())
        .unwrap_or(0);
    let ordered = line["quantity"].as_i64().unwrap_or(0);
    let unit = cents(&line["originalUnitPriceSet"]["shopMoney"]["amount"]);
    let tax_lines: Vec<TaxLine> = list(&line["taxLines"]).map(tax_line).collect();
    let tax = tax_lines
        .iter()
        .filter_map(|tax| {
            tax.amount
                .as_ref()
                .and_then(|a| cents(&Value::from(a.as_str())))
        })
        .reduce(|a, b| a + b)
        .map(money);
    CommonOrderItem {
        item_id: text(&line["id"]),
        // Shopify sends "" or null for a product without a SKU.
        sku: text(&line["sku"]),
        title: text(&line["name"]),
        variant: text(&line["variantTitle"]),
        product_id: text(&line["product"]["id"]),
        variant_id: text(&line["variant"]["id"]),
        listing_id: None,
        vendor: text(&line["vendor"]),
        image_url: text(&line["image"]["url"]),
        hsn_code: None,
        condition: None,
        quantity,
        ordered_quantity: ordered,
        fulfilled_quantity: line["unfulfilledQuantity"]
            .as_i64()
            .map(|unfulfilled| (quantity - unfulfilled).max(0)),
        unit_price: unit.map(money),
        // Before order-level discounts; those are in the order's `discount`.
        line_total: unit.and_then(|unit| unit.checked_mul(quantity)).map(money),
        discount: shop_amount(&line["totalDiscountSet"]),
        tax,
        shipping: None,
        tax_lines,
        gift_message: None,
        status: None,
        cancel_reason: None,
        attributes: attributes(&line["customAttributes"], "key", "value"),
    }
}

fn shipment(fulfillment: &Value) -> Shipment {
    let tracking = &fulfillment["trackingInfo"][0];
    let location = &fulfillment["location"];
    let address = &location["address"];
    Shipment {
        shipment_id: text(&fulfillment["id"]),
        invoice: None,
        name: text(&fulfillment["name"]),
        carrier: text(&tracking["company"]),
        service: None,
        tracking_number: text(&tracking["number"]),
        tracking_url: text(&tracking["url"]),
        // "DELIVERED", "IN_TRANSIT", ... where Shopify knows; else SUCCESS.
        status: text(&fulfillment["displayStatus"]).or_else(|| text(&fulfillment["status"])),
        state: fulfillment_state(fulfillment),
        shipped_at: utc(&fulfillment["createdAt"]),
        in_transit_at: utc(&fulfillment["inTransitAt"]),
        delivered_at: utc(&fulfillment["deliveredAt"]),
        estimated_delivery_at: utc(&fulfillment["estimatedDeliveryAt"]),
        items: list(&fulfillment["fulfillmentLineItems"]["nodes"])
            .map(|line| ShipmentItem {
                item_id: text(&line["lineItem"]["id"]),
                quantity: line["quantity"].as_i64(),
            })
            .collect(),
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

/// Where a Shopify fulfillment is, in the common words: its display status
/// (from the courier's tracking), else its own status. "PICKED_UP" here
/// means the buyer collected it from the store.
fn fulfillment_state(fulfillment: &Value) -> ShipmentState {
    use ShipmentState::*;
    let display = text(&fulfillment["displayStatus"]).unwrap_or_default();
    match display.as_str() {
        "CONFIRMED" | "LABEL_PRINTED" | "LABEL_PURCHASED" | "SUBMITTED" => ReadyToShip,
        "CARRIER_PICKED_UP" | "IN_TRANSIT" | "FULFILLED" | "MARKED_AS_FULFILLED" => InTransit,
        "OUT_FOR_DELIVERY" | "READY_FOR_PICKUP" => OutForDelivery,
        "DELIVERED" | "PICKED_UP" => Delivered,
        "ATTEMPTED_DELIVERY" | "FAILURE" | "NOT_DELIVERED" => DeliveryFailed,
        "CANCELED" | "LABEL_VOIDED" => Cancelled,
        _ => match fulfillment["status"].as_str() {
            Some("SUCCESS") => InTransit,
            Some("OPEN" | "PENDING") => ReadyToShip,
            Some("CANCELLED" | "ERROR" | "FAILURE") => Cancelled,
            _ => Unknown,
        },
    }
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
        // Shopify's delivery status, where it knows one.
        assert_eq!(shipment.status.as_deref(), Some("DELIVERED"));
        assert_eq!(
            shipment.delivered_at.as_deref(),
            Some("2026-11-22T09:00:00Z")
        );
        assert_eq!(
            shipment.tracking_url.as_deref(),
            Some("https://track.example.com/DL123456789IN")
        );
        assert_eq!(shipment.items[0].quantity, Some(2));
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
    fn converts_every_detail() {
        let order = to_common(&mock::orders()[0]);
        assert_eq!(order.payment_method.as_deref(), Some("cod"));
        assert_eq!(order.payment_methods, ["Cash on Delivery (COD)"]);
        assert_eq!(order.email.as_deref(), Some("asha@example.com"));
        // No order phone: the delivery phone.
        assert_eq!(order.phone.as_deref(), Some("+91 98450 00000"));
        let address = order.shipping_address.as_ref().unwrap();
        assert_eq!(address.line1.as_deref(), Some("12 MG Road"));
        assert_eq!(address.state_code.as_deref(), Some("KA"));
        assert!(order.billing_address.is_some());
        assert_eq!(order.tags, ["vip", "repeat"]);
        assert_eq!(order.note.as_deref(), Some("Please call before delivery"));
        assert_eq!(order.attributes[0].name, "gift_wrap");
        assert_eq!(order.fulfillment.channel.as_deref(), Some("Online Store"));
        assert_eq!(order.taxes_included, Some(true));
        assert_eq!(order.refunded.as_deref(), Some("0.00"));
        assert_eq!(order.tax_lines[0].title.as_deref(), Some("IGST"));
        assert_eq!(order.tax_lines[0].rate_percent, Some(5.0));
        assert_eq!(order.tax_lines[0].amount.as_deref(), Some("70.00"));
        assert_eq!(order.shipping_lines[0].title.as_deref(), Some("Standard"));
        assert_eq!(order.shipping_lines[0].price.as_deref(), Some("80.00"));
        // One discount, though listed both as an application and a code.
        assert_eq!(order.discounts.len(), 1);
        assert_eq!(order.discounts[0].code.as_deref(), Some("DIWALI10"));
        assert_eq!(order.discounts[0].kind.as_deref(), Some("code"));
        assert_eq!(order.discounts[0].percentage, Some(10.0));

        let item = &order.items[0];
        assert_eq!(item.variant.as_deref(), Some("Black / M"));
        assert_eq!(item.vendor.as_deref(), Some("ESSDEE"));
        assert_eq!(item.product_id.as_deref(), Some("gid://shopify/Product/1"));
        assert_eq!(
            item.image_url.as_deref(),
            Some("https://cdn.example.com/tshirt.jpg")
        );
        assert_eq!(item.fulfilled_quantity, Some(2));
        assert_eq!(item.tax.as_deref(), Some("70.00"));
        assert_eq!(item.discount.as_deref(), Some("0.00"));
    }

    #[test]
    fn payment_methods() {
        assert_eq!(payment_method(&[]), None);
        assert_eq!(
            payment_method(&["Razorpay".to_string()]).as_deref(),
            Some("prepaid")
        );
        assert_eq!(payment_method(&["COD".to_string()]).as_deref(), Some("cod"));
        // Indian checkout gateways that collect on delivery.
        for gateway in ["Shiprocket COD", "GoKwik COD", "Pay on Delivery"] {
            assert_eq!(
                payment_method(&[gateway.to_string()]).as_deref(),
                Some("cod")
            );
        }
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

    #[test]
    fn an_open_return_outranks_where_the_parcels_are() {
        let mut order = mock::orders()[0].clone();
        order["returnStatus"] = serde_json::json!("RETURN_REQUESTED");
        assert_eq!(
            to_common(&order).shipment_status,
            ShipmentState::ReturnRequested
        );
        order["returnStatus"] = serde_json::json!("IN_PROGRESS");
        assert_eq!(to_common(&order).shipment_status, ShipmentState::Returning);
        order["returnStatus"] = serde_json::json!("RETURNED");
        assert_eq!(to_common(&order).shipment_status, ShipmentState::Returned);
    }

    #[test]
    fn fulfillment_states_in_common_words() {
        let state = |display: Option<&str>, status: &str| {
            fulfillment_state(&serde_json::json!({ "displayStatus": display, "status": status }))
        };
        assert_eq!(
            state(Some("IN_TRANSIT"), "SUCCESS"),
            ShipmentState::InTransit
        );
        assert_eq!(
            state(Some("OUT_FOR_DELIVERY"), "SUCCESS"),
            ShipmentState::OutForDelivery
        );
        assert_eq!(
            state(Some("DELIVERED"), "SUCCESS"),
            ShipmentState::Delivered
        );
        assert_eq!(
            state(Some("ATTEMPTED_DELIVERY"), "SUCCESS"),
            ShipmentState::DeliveryFailed
        );
        assert_eq!(
            state(Some("LABEL_PRINTED"), "SUCCESS"),
            ShipmentState::ReadyToShip
        );
        // Collected from the store by the buyer.
        assert_eq!(
            state(Some("PICKED_UP"), "SUCCESS"),
            ShipmentState::Delivered
        );
        assert_eq!(state(None, "SUCCESS"), ShipmentState::InTransit);
        assert_eq!(state(None, "whatever"), ShipmentState::Unknown);
    }
}
