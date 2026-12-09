//! GET /api/stock?marketplace=amazon[&seller_id=..][&skus=A,B,..][&page=..]
//!
//! The stock each listing shows on the marketplace, read only. Without
//! `skus`, every listing, a page at a time: while `complete` is false, ask
//! again with `page` set to the answer's `next_page`. Flipkart can only be
//! asked by SKU (at most 100 a request).

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::AuthUser,
    error::ApiError,
    marketplace::{
        Marketplace, Tenant,
        stock::{StockQuery, parse_skus},
    },
    state::AppState,
};

#[derive(Deserialize)]
pub struct Params {
    marketplace: Option<String>,
    seller_id: Option<String>,
    /// Comma-separated.
    skus: Option<String>,
    page: Option<String>,
}

pub async fn handler(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Query(params): Query<Params>,
) -> Result<Json<Value>, ApiError> {
    let marketplace = Marketplace::parse(params.marketplace.as_deref())?;
    let query = StockQuery {
        skus: parse_skus(params.skus.as_deref()).map_err(ApiError::BadRequest)?,
        page: params.page.filter(|page| !page.trim().is_empty()),
    };
    let tenant = Tenant {
        org_id: user.org_id.clone(),
        user_id: user.user_id.clone(),
        seller: params.seller_id.filter(|s| !s.trim().is_empty()),
    };
    let page = marketplace.stock(&state, &tenant, &query).await?;
    Ok(Json(json!({
        "authorized": true,
        "user_id": user.user_id,
        "org_id": user.org_id,
        "marketplace": marketplace.code(),
        "seller_id": page.seller_id,
        "count": page.items.len(),
        // false: more listings are left; ask again with page = next_page.
        "complete": page.complete,
        "next_page": page.next_page,
        "not_found": page.not_found,
        "warnings": page.warnings,
        "items": page.items,
    })))
}
