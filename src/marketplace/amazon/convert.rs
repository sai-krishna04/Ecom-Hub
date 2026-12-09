//! Amazon order (Orders API 2026-01-01 `Order`) -> the common OMS order format.
//!
//! Buyer, recipient (delivery address), packages and the other parts are
//! asked for (`includedData`). If Amazon refuses buyer or recipient to the
//! app, `customer`, `email` and the addresses are empty.

use serde_json::Value;

use super::NAME;
use crate::marketplace::order::{
    Address, Attribute, CommonOrder, CommonOrderItem, Discount, Fulfillment, Location, Shipment,
    ShipmentItem, ShipmentState, Status, amount, cents, distinct_locations, is_cash_on_delivery,
    lower, money, sum, text, texts, utc,
};

pub fn to_common(order: &Value) -> CommonOrder {
    let fulfillment = &order["fulfillment"];
    let marketplace_status = text(&fulfillment["fulfillmentStatus"]);
    let lines: Vec<&Value> = list(&order["orderItems"]).collect();
    let delivery = &order["recipient"]["deliveryAddress"];
    let shipping_address = address(delivery);

    // Line amounts of the kinds `wanted`, summed over all lines.
    let by_kind = |wanted: fn(&str) -> bool| sum(lines.iter().map(|line| kind_total(line, wanted)));

    let shipments: Vec<Shipment> = list(&order["packages"])
        .map(|package| Shipment {
            shipment_id: text(&package["packageReferenceId"]),
            carrier: text(&package["carrier"]),
            service: text(&package["shippingService"]),
            tracking_number: text(&package["trackingNumber"]),
            status: text(&package["packageStatus"]["detailedStatus"])
                .or_else(|| text(&package["packageStatus"]["status"])),
            state: package_state(&package["packageStatus"]),
            shipped_at: utc(&package["shipTime"]),
            items: list(&package["packageItems"])
                .map(|item| ShipmentItem {
                    item_id: text(&item["orderItemId"]),
                    quantity: item["quantity"].as_i64(),
                })
                .collect(),
            ship_from: ship_from(&package["shipFromAddress"]),
            ..Shipment::default()
        })
        .collect();

    // The promotions applied to any line, once each.
    let mut discounts: Vec<Discount> = Vec::new();
    for id in lines
        .iter()
        .flat_map(|line| list(&line["promotion"]["breakdowns"]))
        .filter_map(|promotion| text(&promotion["promotionId"]))
    {
        if !discounts
            .iter()
            .any(|d| d.code.as_deref() == Some(id.as_str()))
        {
            discounts.push(Discount {
                code: Some(id),
                kind: Some("promotion".to_string()),
                ..Discount::default()
            });
        }
    }

    // The buyer's own tax registration (business orders).
    let buyer_tax_id = list(&order["tax"]["taxRegistrations"])
        .find(|reg| reg["entityType"].as_str() == Some("BUYER"))
        .and_then(|reg| text(&reg["taxRegistrationNumber"]));

    let mut attributes: Vec<Attribute> = list(&order["orderAliases"])
        .filter_map(|alias| {
            Some(Attribute {
                name: text(&alias["aliasType"])?,
                value: text(&alias["aliasId"]),
            })
        })
        .collect();
    if let Some(status) = text(&order["preFulfillment"]["preFulfillmentStatus"]) {
        attributes.push(Attribute {
            name: "PRE_FULFILLMENT_STATUS".to_string(),
            value: Some(status),
        });
    }
    if let Some(preference) = text(&order["tax"]["taxInvoicing"]["buyerInvoicePreference"]) {
        attributes.push(Attribute {
            name: "BUYER_INVOICE_PREFERENCE".to_string(),
            value: Some(preference),
        });
    }

    // How the buyer pays (PAYMENT): "CashOnDelivery", "Standard" (prepaid)...
    let payment_methods: Vec<String> = list(&order["payment"]["paymentExecutions"])
        .filter_map(|execution| text(&execution["paymentMethod"]))
        .fold(Vec::new(), |mut methods, method| {
            if !methods.contains(&method) {
                methods.push(method);
            }
            methods
        });
    let payment_method = (!payment_methods.is_empty()).then(|| {
        if payment_methods.iter().any(|m| is_cash_on_delivery(m)) {
            "cod".to_string()
        } else {
            "prepaid".to_string()
        }
    });
    let status = returned_or(&order["packages"], status(marketplace_status.as_deref()));
    // Why it was cancelled (CANCELLATION): the reason on the cancelled lines.
    let cancel_reason = lines
        .iter()
        .find_map(|line| text(&line["cancellation"]["cancellationExecution"]["cancelReason"]));

    CommonOrder {
        marketplace: NAME,
        order_id: text(&order["orderId"]).unwrap_or_default(),
        status,
        payment_method,
        payment_methods,
        // Amazon gives no cancellation time; the order's last change is the
        // cancellation when the whole order is cancelled.
        cancelled_at: (status == Status::Cancelled)
            .then(|| utc(&order["lastUpdatedTime"]))
            .flatten(),
        cancel_reason,
        fulfillment_status: marketplace_status.as_deref().map(str::to_lowercase),
        shipment_status: ShipmentState::overall(
            &shipments.iter().map(|s| s.state).collect::<Vec<_>>(),
            status,
        ),
        marketplace_status,
        ordered_at: utc(&order["createdTime"]),
        updated_at: utc(&order["lastUpdatedTime"]),
        customer: shipping_address
            .as_ref()
            .and_then(|a| a.name.clone())
            .or_else(|| text(&order["buyer"]["buyerName"])),
        account_name: text(&order["buyer"]["buyerName"]),
        // A masked relay address that forwards to the buyer.
        email: text(&order["buyer"]["buyerEmail"]),
        phone: shipping_address.as_ref().and_then(|a| a.phone.clone()),
        buyer_tax_id,
        ship_to: shipping_address.as_ref().and_then(Address::place),
        shipping_address,
        // Amazon delivers what it ships: from the address on each package;
        // an order that has not shipped has none yet.
        ship_from: distinct_locations(shipments.iter().filter_map(|s| s.ship_from.clone())),
        currency: text(&order["proceeds"]["grandTotal"]["currencyCode"]).or_else(|| {
            lines
                .iter()
                .find_map(|line| text(&line["proceeds"]["proceedsTotal"]["currencyCode"]))
        }),
        subtotal: by_kind(|kind| kind == "ITEM"),
        discount: by_kind(is_discount),
        shipping: by_kind(|kind| kind == "SHIPPING"),
        tax: by_kind(|kind| kind.contains("TAX")),
        total: amount(&order["proceeds"]["grandTotal"]["amount"]),
        discounts,
        items: lines.iter().map(|line| item(line)).collect(),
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
        programs: texts(&order["programs"]),
        attributes,
        raw: order.clone(),
        ..CommonOrder::default()
    }
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn is_discount(kind: &str) -> bool {
    kind.contains("DISCOUNT") || kind.contains("PROMOTION")
}

/// The sum of a line's proceeds breakdowns of the kinds `wanted`, in cents.
fn kind_total(line: &Value, wanted: fn(&str) -> bool) -> Option<i64> {
    let parts: Vec<i64> = list(&line["proceeds"]["breakdowns"])
        .filter(|part| part["type"].as_str().is_some_and(wanted))
        .filter_map(|part| cents(&part["subtotal"]["amount"]))
        .collect();
    (!parts.is_empty()).then(|| parts.iter().sum())
}

/// Amazon keeps an order at SHIPPED when its parcel comes back to the seller
/// (RTO): only the package says so (status UNDELIVERABLE, detailed status
/// RETURNING_TO_SELLER or RETURNED_TO_SELLER). When every package of a
/// shipped order is on its way back or back, the order counts as returned.
fn returned_or(packages: &Value, status: Status) -> Status {
    let packages: Vec<&Value> = list(packages).collect();
    let returned = |package: &&Value| {
        let state = &package["packageStatus"];
        let detailed = text(&state["detailedStatus"])
            .unwrap_or_default()
            .to_uppercase();
        let overall = text(&state["status"]).unwrap_or_default().to_uppercase();
        // Exact values only: a word such as NOT_RETURNED must not count.
        matches!(
            detailed.as_str(),
            "RETURNING_TO_SELLER" | "RETURNED_TO_SELLER"
        ) || overall == "UNDELIVERABLE"
    };
    // Only a wholly shipped order: a partly shipped one still has items to
    // ship, and calling it returned would hide them.
    let shipped = status == Status::Fulfilled;
    if shipped && !packages.is_empty() && packages.iter().all(returned) {
        Status::Returned
    } else {
        status
    }
}

/// Where an Amazon package is (`packageStatus`), in the common words: the
/// detailed status where Amazon gives one, else the main one.
fn package_state(package_status: &Value) -> ShipmentState {
    use ShipmentState::*;
    let word = |key| {
        text(&package_status[key])
            .unwrap_or_default()
            .to_uppercase()
    };
    let detailed = match word("detailedStatus").as_str() {
        "PENDING_SCHEDULE" | "PENDING_PICK_UP" | "PENDING_DROP_OFF" => ReadyToShip,
        "PICKED_UP" | "DROPPED_OFF" | "AT_ORIGIN_FC" | "AT_DESTINATION_FC" | "IN_TRANSIT" => {
            InTransit
        }
        "OUT_FOR_DELIVERY" => OutForDelivery,
        "DELIVERED" => Delivered,
        "REJECTED_BY_BUYER" | "UNDELIVERABLE" | "DELIVERY_ATTEMPTED" | "DELIVERY_FAILED" => {
            DeliveryFailed
        }
        "RETURNING_TO_SELLER" => Returning,
        "RETURNED_TO_SELLER" => Returned,
        "LABEL_CANCELLED" | "CANCELLED" => Cancelled,
        "LOST" | "DAMAGED" => Lost,
        _ => Unknown,
    };
    if detailed != Unknown {
        return detailed;
    }
    match word("status").as_str() {
        "PENDING" => ReadyToShip,
        "IN_TRANSIT" => InTransit,
        "OUT_FOR_DELIVERY" => OutForDelivery,
        "DELIVERED" => Delivered,
        "UNDELIVERABLE" => DeliveryFailed,
        "CANCELLED" => Cancelled,
        _ => Unknown,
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
    let product = &line["product"];
    let unit = &product["price"]["unitPrice"]["amount"];
    // A cancelled line has nothing left on the order, as with Flipkart and
    // Shopify; `ordered_quantity` keeps what was ordered.
    let cancellation = &line["cancellation"]["cancellationExecution"];
    let cancelled = !cancellation.is_null();
    CommonOrderItem {
        item_id: text(&line["orderItemId"]),
        sku: text(&product["sellerSku"]),
        title: text(&product["title"]),
        listing_id: text(&product["asin"]),
        condition: text(&product["condition"]["conditionType"]),
        quantity: if cancelled { 0 } else { ordered },
        status: cancelled.then(|| "cancelled".to_string()),
        cancel_reason: text(&cancellation["cancelReason"]),
        ordered_quantity: ordered,
        fulfilled_quantity: line["fulfillment"]["quantityFulfilled"].as_i64(),
        unit_price: amount(unit),
        line_total: amount(&line["proceeds"]["proceedsTotal"]["amount"]).or_else(|| {
            cents(unit)
                .and_then(|unit| unit.checked_mul(ordered))
                .map(money)
        }),
        discount: kind_total(line, is_discount).map(money),
        tax: kind_total(line, |kind| kind.contains("TAX")).map(money),
        shipping: kind_total(line, |kind| kind == "SHIPPING").map(money),
        gift_message: text(&line["fulfillment"]["packing"]["giftOption"]["giftMessage"]),
        ..CommonOrderItem::default()
    }
}

fn address(address: &Value) -> Option<Address> {
    Address {
        name: text(&address["name"]),
        company: text(&address["companyName"]),
        line1: text(&address["addressLine1"]),
        line2: text(&address["addressLine2"]),
        line3: text(&address["addressLine3"]),
        district: text(&address["districtOrCounty"]),
        city: text(&address["city"]).or_else(|| text(&address["municipality"])),
        state: text(&address["stateOrRegion"]),
        postal_code: text(&address["postalCode"]),
        country: text(&address["countryCode"]),
        phone: text(&address["phone"]),
        kind: lower(&address["addressType"]),
        ..Address::default()
    }
    .known()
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
    use serde_json::json;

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
    fn a_parcel_back_with_the_seller_is_a_return() {
        let package = |status: &str, detailed: &str| json!({ "packageStatus": { "status": status, "detailedStatus": detailed } });
        let back = json!([package("UNDELIVERABLE", "RETURNED_TO_SELLER")]);
        assert_eq!(returned_or(&back, Status::Fulfilled), Status::Returned);
        let going_back = json!([package("IN_TRANSIT", "RETURNING_TO_SELLER")]);
        assert_eq!(
            returned_or(&going_back, Status::Fulfilled),
            Status::Returned
        );
        // One of two parcels delivered: not a return.
        let mixed = json!([
            package("UNDELIVERABLE", "RETURNED_TO_SELLER"),
            package("DELIVERED", "DELIVERED")
        ]);
        assert_eq!(returned_or(&mixed, Status::Fulfilled), Status::Fulfilled);
        // Partly shipped: the returned parcel does not hide the unshipped items.
        assert_eq!(
            returned_or(&back, Status::PartiallyFulfilled),
            Status::PartiallyFulfilled
        );
        // A status merely mentioning "return" is not a return.
        let not_returned = json!([package("DELIVERED", "NOT_RETURNED")]);
        assert_eq!(
            returned_or(&not_returned, Status::Fulfilled),
            Status::Fulfilled
        );
        // Cancelled stays cancelled; no packages changes nothing.
        // (See also payment_and_cancellation_are_read.)
        assert_eq!(returned_or(&back, Status::Cancelled), Status::Cancelled);
        assert_eq!(
            returned_or(&json!([]), Status::Fulfilled),
            Status::Fulfilled
        );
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

    #[test]
    fn converts_every_part_of_a_business_order() {
        let order = orders()
            .into_iter()
            .find(|o| o["orderId"] == "028-1234567-8901234")
            .unwrap();
        let order = to_common(&order);
        assert_eq!(order.buyer_tax_id.as_deref(), Some("TR1234567890"));
        assert_eq!(
            order.email.as_deref(),
            Some("buyer-email@marketplace.amazon.com.tr")
        );
        // This order's delivery address carries no phone.
        assert_eq!(order.phone, None);
        let address = order.shipping_address.unwrap();
        assert_eq!(address.name.as_deref(), Some("Mehmet Yilmaz"));
        assert_eq!(address.line1.as_deref(), Some("Istiklal Caddesi No:42"));
        assert_eq!(address.district.as_deref(), Some("Beyoglu"));
        assert_eq!(address.kind.as_deref(), Some("commercial"));
        assert_eq!(order.attributes[0].name, "SELLER_ORDER_ID");
        assert_eq!(
            order.attributes[0].value.as_deref(),
            Some("TR-ORDER-2025-001")
        );
        assert_eq!(order.items[0].listing_id.as_deref(), Some("B09V3KXJPB"));
        assert_eq!(order.items[0].condition.as_deref(), Some("NEW"));
        assert_eq!(order.items[0].fulfilled_quantity, Some(2));
    }

    #[test]
    fn tax_promotions_and_gifts() {
        let all = orders();
        let taxed = to_common(
            all.iter()
                .find(|o| o["orderId"] == "114-9876543-1234567")
                .unwrap(),
        );
        assert_eq!(taxed.tax.as_deref(), Some("10.00"));
        assert_eq!(taxed.items[0].tax.as_deref(), Some("10.00"));
        assert_eq!(taxed.subtotal.as_deref(), Some("39.99"));
        assert_eq!(taxed.phone.as_deref(), Some("+1 206 555 0100"));

        let gift = to_common(&all[1]);
        assert_eq!(gift.discounts.len(), 1);
        assert_eq!(gift.discounts[0].code.as_deref(), Some("BR-NATAL-2024"));
        assert!(
            gift.items[0]
                .gift_message
                .as_deref()
                .unwrap()
                .starts_with("Feliz Natal")
        );

        let shipped = to_common(&all[0]);
        assert_eq!(
            shipped.shipments[0].service.as_deref(),
            Some("DPD Next Day Delivery")
        );
        assert_eq!(
            shipped.shipments[0].items[0].item_id.as_deref(),
            Some("20276543210987")
        );
        let address = shipped.shipping_address.unwrap();
        assert_eq!(address.line1.as_deref(), Some("45 Oak Avenue"));
        assert_eq!(address.kind.as_deref(), Some("residential"));
    }

    #[test]
    fn payment_and_cancellation_are_read() {
        let order = json!({
            "orderId": "171-1", "createdTime": "2026-12-01T10:00:00Z",
            "lastUpdatedTime": "2026-12-01T12:00:00Z",
            "fulfillment": { "fulfillmentStatus": "CANCELLED" },
            "payment": { "paymentExecutions": [
                { "paymentMethod": "CashOnDelivery", "paymentAmount": { "amount": "353.76" } }
            ]},
            "orderItems": [{
                "orderItemId": "I1", "quantityOrdered": 2,
                "cancellation": { "cancellationExecution": {
                    "cancelReason": "Buyer requested cancellation", "cancelledBy": "AMAZON" } }
            }]
        });
        let common = to_common(&order);
        assert_eq!(common.status, Status::Cancelled);
        assert_eq!(common.payment_method.as_deref(), Some("cod"));
        assert_eq!(common.payment_methods, ["CashOnDelivery"]);
        assert_eq!(
            common.cancel_reason.as_deref(),
            Some("Buyer requested cancellation")
        );
        assert_eq!(common.cancelled_at.as_deref(), Some("2026-12-01T12:00:00Z"));
        let item = &common.items[0];
        assert_eq!((item.quantity, item.ordered_quantity), (0, 2));
        assert_eq!(item.status.as_deref(), Some("cancelled"));

        let prepaid = json!({ "payment": { "paymentExecutions": [{ "paymentMethod": "Standard" }] },
                              "fulfillment": { "fulfillmentStatus": "SHIPPED" } });
        let common = to_common(&prepaid);
        assert_eq!(common.payment_method.as_deref(), Some("prepaid"));
        assert_eq!(common.cancelled_at, None);
    }

    #[test]
    fn package_states_in_common_words() {
        let state = |status: &str, detailed: &str| {
            package_state(&json!({ "status": status, "detailedStatus": detailed }))
        };
        assert_eq!(
            state("PENDING", "PENDING_PICK_UP"),
            ShipmentState::ReadyToShip
        );
        assert_eq!(state("IN_TRANSIT", "PICKED_UP"), ShipmentState::InTransit);
        assert_eq!(
            state("IN_TRANSIT", "OUT_FOR_DELIVERY"),
            ShipmentState::OutForDelivery
        );
        assert_eq!(state("DELIVERED", "DELIVERED"), ShipmentState::Delivered);
        assert_eq!(
            state("UNDELIVERABLE", "RETURNING_TO_SELLER"),
            ShipmentState::Returning
        );
        assert_eq!(
            state("UNDELIVERABLE", "RETURNED_TO_SELLER"),
            ShipmentState::Returned
        );
        assert_eq!(
            state("UNDELIVERABLE", "REJECTED_BY_BUYER"),
            ShipmentState::DeliveryFailed
        );
        assert_eq!(
            state("CANCELLED", "LABEL_CANCELLED"),
            ShipmentState::Cancelled
        );
        // A detailed word not known yet: the main status still tells.
        assert_eq!(
            state("IN_TRANSIT", "SOMETHING_NEW"),
            ShipmentState::InTransit
        );
        assert_eq!(state("", ""), ShipmentState::Unknown);
    }

    #[test]
    fn the_order_shows_where_its_packages_are() {
        let mut order = json!({
            "orderId": "408-1", "fulfillment": { "fulfillmentStatus": "SHIPPED" },
            "packages": [
                { "packageReferenceId": "1", "packageStatus": { "status": "DELIVERED", "detailedStatus": "DELIVERED" } },
                { "packageReferenceId": "2", "packageStatus": { "status": "IN_TRANSIT", "detailedStatus": "OUT_FOR_DELIVERY" } }
            ]
        });
        let common = to_common(&order);
        assert_eq!(common.shipments[1].state, ShipmentState::OutForDelivery);
        assert_eq!(common.shipment_status, ShipmentState::OutForDelivery);

        order["fulfillment"]["fulfillmentStatus"] = json!("UNSHIPPED");
        order["packages"] = json!([]);
        assert_eq!(to_common(&order).shipment_status, ShipmentState::NotShipped);
    }
}
