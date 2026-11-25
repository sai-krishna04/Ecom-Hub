//! Amazon's SP-API sandbox, switched on with `AMAZON_SANDBOX=true`.
//!
//! The sandbox is a practice copy of the API. It checks the access token like
//! the real one, but it holds no real orders: it only answers a few fixed test
//! requests with fixed mock orders, and it matches requests by their exact
//! values. So in sandbox mode the requested dates are ignored and these
//! documented test values are sent instead.
//!
//! Use it to prove that the credentials, the access token and the whole path
//! to Frappe work, before the app is allowed onto the real API.

/// Sandbox host for the seller's region (Amazon India is in `eu`).
pub fn host(region: &str) -> &'static str {
    match region {
        "na" => "https://sandbox.sellingpartnerapi-na.amazon.com",
        "fe" => "https://sandbox.sellingpartnerapi-fe.amazon.com",
        _ => "https://sandbox.sellingpartnerapi-eu.amazon.com",
    }
}

const ALL_PARTS: &str =
    "BUYER,RECIPIENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,FULFILLMENT,PACKAGES";

/// The one search request the sandbox answers in each region; it returns a
/// single mock order. A sandbox host refuses marketplaces from another
/// region, so each region has its own test request (checked against the
/// real sandbox):
///
/// ```text
/// eu  United Kingdom  -> order 202-7654321-1098765
/// na  Brazil          -> order 171-2345678-9012345
/// fe  Japan           -> order 250-1234567-8901234
/// ```
pub fn search_query(region: &str) -> Vec<(&'static str, String)> {
    let query: &[(&str, &str)] = match region {
        "na" => &[
            ("createdAfter", "2024-12-20T00:00:00Z"),
            ("marketplaceIds", "A2Q3Y263D00KWC"),
            (
                "includedData",
                "BUYER,RECIPIENT,PROCEEDS,FULFILLMENT,TAX,PAYMENT",
            ),
        ],
        "fe" => &[
            ("createdAfter", "2024-12-25T00:00:00Z"),
            ("marketplaceIds", "A1VC38T7YXB528"),
            ("includedData", ALL_PARTS),
        ],
        // The Europe test request must carry this page token to be answered.
        _ => &[
            ("createdAfter", "2024-12-23T00:00:00Z"),
            ("marketplaceIds", "A1F83G8C2ARO7P"),
            ("includedData", ALL_PARTS),
            ("paginationToken", "9ZhB4RmVyc2lvbiAxLjAgb2YgdGhl"),
        ],
    };
    query
        .iter()
        .map(|(name, value)| (*name, value.to_string()))
        .collect()
}

/// The order IDs the sandbox knows, each with the `includedData` it expects.
/// Any other order ID is sent with the first entry's value.
const ORDERS: [(&str, &str); 3] = [
    ("171-9876543-2109876", ALL_PARTS),
    (
        "028-1234567-8901234",
        "BUYER,RECIPIENT,PROCEEDS,FULFILLMENT,TAX",
    ),
    ("114-9876543-1234567", "RECIPIENT,PROCEEDS,FULFILLMENT"),
];

pub fn included_data_for(order_id: &str) -> &'static str {
    ORDERS
        .iter()
        .find(|(known_id, _)| *known_id == order_id)
        .unwrap_or(&ORDERS[0])
        .1
}

pub fn known_order_ids() -> Vec<&'static str> {
    ORDERS.iter().map(|(order_id, _)| *order_id).collect()
}
