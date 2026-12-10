//! Stock as each marketplace shows it, in one shape for all three.
//!
//! ```text
//! Amazon    Listings Items API, searchListingsItems (summaries,
//!           fulfillmentAvailability): every listing, 20 a page, or the SKUs
//!           asked for.
//! Flipkart  Listings API v3, GET /sellers/listings/v3/{sku},{sku},...: only
//!           by SKU (Flipkart cannot list them all), 10 at a time.
//! Shopify   GraphQL productVariants with their inventory levels: every
//!           variant, 50 a page, or the SKUs asked for.
//! ```
//!
//! Reading only: nothing here changes a marketplace.

use serde::Serialize;

/// Most SKUs one request may ask for.
pub const MAX_SKUS: usize = 100;

/// One listing and the stock the marketplace shows for it.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct StockLevel {
    pub sku: String,
    pub title: Option<String>,
    /// Units the marketplace offers for sale now: the seller-fulfilled
    /// quantity at Amazon (not FBA), the enabled locations' inventory at
    /// Flipkart, the locations' "available" at Shopify. `None` if the
    /// marketplace does not count it (a Shopify variant not tracked).
    pub quantity: Option<i64>,
    /// The listing's status in the marketplace's words ("BUYABLE",
    /// "ACTIVE", ...).
    pub status: Option<String>,
    /// The marketplace's product: ASIN, Flipkart FSN, Shopify product ID.
    pub product_id: Option<String>,
    /// The listing itself: Flipkart listing ID, Shopify variant ID.
    pub listing_id: Option<String>,
    /// Shopify's inventory item ID (needed to change its stock).
    pub inventory_item_id: Option<String>,
    /// The colour the listing names, in the marketplace's words (Amazon's
    /// `color` attribute, e.g. "Cool Matcha"). `None` where not given.
    pub colour: Option<String>,
    /// The listing's main picture (Amazon's main image, the Shopify
    /// variant's image or else its product's first picture).
    pub image: Option<String>,
    /// Where the stock is: Amazon fulfillment channels ("DEFAULT" is the
    /// seller's own), Flipkart and Shopify locations.
    pub locations: Vec<StockAtLocation>,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct StockAtLocation {
    pub location_id: Option<String>,
    pub name: Option<String>,
    /// For sale now.
    pub available: Option<i64>,
    /// Physically there, sold or not (Shopify).
    pub on_hand: Option<i64>,
    /// Sold, not yet shipped (Shopify).
    pub committed: Option<i64>,
    /// "ENABLED" or "DISABLED" (Flipkart).
    pub status: Option<String>,
}

/// One answer: a page of listings, or the SKUs asked for.
#[derive(Debug, Default)]
pub struct StockPage {
    pub items: Vec<StockLevel>,
    pub seller_id: String,
    /// `false` if more listings are left: ask again with `next_page`.
    pub complete: bool,
    /// Where the next request starts, when not complete.
    pub next_page: Option<String>,
    /// SKUs asked for that the marketplace does not have.
    pub not_found: Vec<String>,
    pub warnings: Vec<String>,
}

/// What a stock request asks for.
#[derive(Debug, Default)]
pub struct StockQuery {
    /// Only these SKUs; empty for every listing (not possible at Flipkart).
    pub skus: Vec<String>,
    /// Continue where the last answer stopped (its `next_page`).
    pub page: Option<String>,
}

/// The SKUs of a request: comma-separated, trimmed, duplicates and empty
/// ones dropped. A SKU cannot hold a comma, and at most `MAX_SKUS` are
/// asked for at once.
pub fn parse_skus(text: Option<&str>) -> Result<Vec<String>, String> {
    let mut skus: Vec<String> = Vec::new();
    for sku in text.unwrap_or_default().split(',').map(str::trim) {
        if sku.is_empty() || skus.iter().any(|known| known == sku) {
            continue;
        }
        if sku.len() > 100 || sku.chars().any(char::is_control) {
            return Err(format!("{sku:?} is not a SKU"));
        }
        skus.push(sku.to_string());
    }
    if skus.len() > MAX_SKUS {
        return Err(format!("at most {MAX_SKUS} SKUs at once"));
    }
    Ok(skus)
}

/// The sum of the quantities that are known; `None` if none is.
pub fn total(quantities: impl Iterator<Item = Option<i64>>) -> Option<i64> {
    quantities.fold(None, |sum, quantity| match (sum, quantity) {
        (sum, None) => sum,
        (None, Some(q)) => Some(q),
        (Some(s), Some(q)) => Some(s + q),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skus_are_split_trimmed_and_deduplicated() {
        assert_eq!(
            parse_skus(Some(" A-1, B_2 ,,A-1 ")).unwrap(),
            vec!["A-1".to_string(), "B_2".to_string()]
        );
        assert!(parse_skus(None).unwrap().is_empty());
        assert!(parse_skus(Some("a\nb")).is_err());
        let many: Vec<String> = (0..=MAX_SKUS).map(|i| format!("S{i}")).collect();
        assert!(parse_skus(Some(&many.join(","))).is_err());
    }

    #[test]
    fn totals_count_only_known_quantities() {
        assert_eq!(total([Some(2), None, Some(3)].into_iter()), Some(5));
        assert_eq!(total([None, None].into_iter()), None);
        assert_eq!(total(std::iter::empty()), None);
    }
}
